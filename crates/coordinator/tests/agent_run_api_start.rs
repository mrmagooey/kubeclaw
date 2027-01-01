//! The start of the external agent-run API (docs/specs/2026-12-02-v2-agent-run-api.md 8, 10, 14), driven through `ApiRunStarter` (the HTTP
//! routes come with a later task): admission, the check order, idempotency, the caps and quotas that must not burn a key, the cleanup of a
//! failed start, approvals, resume, and the delivery worker's `api_run` branch.
//!
//! The model is a scripted provider: every run request pops the next script (`None` holds the request forever). Tests wait on events (a
//! request arriving, the background set draining), never on fixed sleeps. Every refusal test has an accepted twin that differs only in the
//! property under test.

mod common;

use async_trait::async_trait;
use common::{insert_tool, insert_user, rich_deps, RecordingSink};
use kubeclaw_coordinator::config::BackgroundConfig;
use kubeclaw_coordinator::jobs::{FakeJobRunner, JobResult};
use kubeclaw_coordinator::llm::{CompletionRequest, CompletionStream, LlmProvider, StreamEvent};
use kubeclaw_coordinator::task::background::BackgroundJobs;
use kubeclaw_coordinator::task::delivery::DeliveryOutcome;
use kubeclaw_coordinator::task::tools::JoinTasksBuiltin;
use kubeclaw_coordinator::task::{agent_pass, task_tick_and_wait};
use kubeclaw_coordinator::turn::agent::api::{
    api_run_id, lost_cap_refusal, ApiRefusal, ApiRunStarter, ApiStartOutcome, ApiStartRequest,
};
use kubeclaw_coordinator::turn::agent::launcher::TurnAgentLauncher;
use kubeclaw_coordinator::turn::agent::{
    calls_left_note, run_metrics, validate_api_start, ApiStart,
};
use kubeclaw_coordinator::turn::control::{AgentRunLimits, TurnControl};
use kubeclaw_coordinator::turn::tools::{BuiltinTool, CallMeta};
use kubeclaw_coordinator::turn::TurnDeps;
use kubeclaw_coordinator::FakeCapability;
use kubeclaw_store::agent_run::{self, ApiRun, ApiRunState};
use kubeclaw_store::conversation::EraseBy;
use kubeclaw_store::registry::{ensure_api_channel, API_CHANNEL_INSTANCE};
use kubeclaw_store::task::{self as store_task, TaskId};
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use uuid::Uuid;

/// The metric counters are process-global: tests that compare them run one at a time.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
const WAIT: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_millis(25);
const LEASE: Duration = Duration::from_millis(400);
const ALL: [&str; 4] = [
    "api:agent_runs",
    "agent:general",
    "tool:plain",
    "tool:reg_gated",
];

// ------------------------------------------------------------------------------------------------ the model

/// Each run request pops the next script; `None` never answers. Requests are recorded.
struct Scripted {
    turns: Mutex<VecDeque<Option<Vec<StreamEvent>>>>,
    requests: Mutex<Vec<CompletionRequest>>,
    entered: tokio::sync::Notify,
}

impl Scripted {
    fn new(turns: Vec<Option<Vec<StreamEvent>>>) -> Arc<Self> {
        Arc::new(Scripted {
            turns: Mutex::new(turns.into()),
            requests: Mutex::default(),
            entered: tokio::sync::Notify::new(),
        })
    }
    fn requests(&self) -> Vec<CompletionRequest> {
        self.requests.lock().unwrap().clone()
    }
    fn tool_names(&self, request: usize) -> Vec<String> {
        let mut names: Vec<String> = self.requests()[request]
            .tools
            .iter()
            .map(|t| t.name.clone())
            .collect();
        names.sort();
        names
    }
    async fn wait_requests(&self, n: usize) {
        tokio::time::timeout(WAIT, async {
            loop {
                let notified = self.entered.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if self.requests.lock().unwrap().len() >= n {
                    return;
                }
                notified.await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("fewer than {n} model requests arrived"));
    }
}

#[async_trait]
impl LlmProvider for Scripted {
    async fn complete(&self, req: CompletionRequest) -> anyhow::Result<CompletionStream> {
        self.requests.lock().unwrap().push(req);
        self.entered.notify_waiters();
        match self.turns.lock().unwrap().pop_front() {
            Some(Some(events)) => Ok(Box::pin(futures::stream::iter(
                events.into_iter().map(Ok).collect::<Vec<_>>(),
            ))),
            Some(None) => Ok(Box::pin(futures::stream::pending())),
            None => Err(anyhow::anyhow!("Scripted: no scripted turn left")),
        }
    }
    fn supports_images(&self) -> bool {
        true
    }
}

fn text(t: &str) -> Option<Vec<StreamEvent>> {
    Some(vec![
        StreamEvent::TextDelta(t.to_string()),
        StreamEvent::End {
            stop_reason: "end_turn".into(),
        },
    ])
}

fn tool_call(id: &str, name: &str) -> Option<Vec<StreamEvent>> {
    Some(vec![
        StreamEvent::ToolCall {
            id: id.to_string(),
            name: name.to_string(),
            arguments: json!({}),
        },
        StreamEvent::End {
            stop_reason: "tool_use".into(),
        },
    ])
}

// ------------------------------------------------------------------------------------------------ the world

impl W {
    /// A gate of its own: the test takes the lock by hand, outside the launcher's.
    fn launcher_gate(&self) -> agent_run::ApiStartGate {
        agent_run::ApiStartGate::new(1)
    }
}

struct W {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    deps: Arc<TurnDeps>,
    launcher: Arc<TurnAgentLauncher>,
    llm: Arc<Scripted>,
    sink: Arc<RecordingSink>,
    ann: PrincipalId,
}

/// Which of the two operator steps and the user grants are in place (spec 8.1).
#[derive(Clone, Copy)]
struct Setup {
    user: bool,
    binding: bool,
    ceiling: bool,
}

const FULL: Setup = Setup {
    user: true,
    binding: true,
    ceiling: true,
};

/// A role with `invoke` on `resources`, bound to `kind`/`subject`. Returns the role name.
async fn role_with(pool: &PgPool, resources: &[&str]) -> (Uuid, String) {
    let id = Uuid::new_v4();
    let name = format!("api-runner-{id}");
    sqlx::query("INSERT INTO role (id, name) VALUES ($1, $2)")
        .bind(id)
        .bind(&name)
        .execute(pool)
        .await
        .unwrap();
    for r in resources {
        sqlx::query(
            "INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, 'invoke', $2)",
        )
        .bind(id)
        .bind(r)
        .execute(pool)
        .await
        .unwrap();
    }
    (id, name)
}

async fn bind(pool: &PgPool, role: Uuid, kind: &str, subject: &str) {
    sqlx::query("INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, $2, $3)")
        .bind(role)
        .bind(kind)
        .bind(subject)
        .execute(pool)
        .await
        .unwrap();
}

async fn grant_api(pool: &PgPool, user: PrincipalId, resources: &[&str], setup: Setup) {
    let (role, name) = role_with(pool, resources).await;
    if setup.user {
        bind(pool, role, "user", &user.0.to_string()).await;
    }
    if setup.binding {
        bind(pool, role, "channel_instance", API_CHANNEL_INSTANCE).await;
    }
    if setup.ceiling {
        sqlx::query("UPDATE channel_instance SET ceiling_role = $1 WHERE id = $2")
            .bind(&name)
            .bind(API_CHANNEL_INSTANCE)
            .execute(pool)
            .await
            .unwrap();
    }
}

fn job_ok(text: &str) -> JobResult {
    JobResult::Ok(json!({"content": [{"type": "text", "text": text}], "isError": false}))
}

async fn world_with(
    turns: Vec<Option<Vec<StreamEvent>>>,
    limits: AgentRunLimits,
    setup: Setup,
) -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    ensure_api_channel(&pool).await.unwrap();
    let ann = insert_user(&pool, "ann").await;
    for t in ["plain", "reg_gated"] {
        insert_tool(&pool, t).await;
    }
    sqlx::query("UPDATE tool_manifest SET requires_approval = true WHERE name = 'reg_gated'")
        .execute(&pool)
        .await
        .unwrap();
    grant_api(&pool, ann, &ALL, setup).await;
    let llm = Scripted::new(turns);
    let sink = Arc::new(RecordingSink::default());
    let mut deps = rich_deps(
        pool.clone(),
        llm.clone(),
        Arc::new(FakeCapability::new(vec![], HashMap::new())),
        sink.clone(),
    );
    deps.jobs = Arc::new(FakeJobRunner::new(HashMap::from([
        ("plain".to_string(), job_ok("plain-out")),
        ("reg_gated".to_string(), job_ok("gated-out")),
    ])));
    deps.background = Arc::new(BackgroundJobs::new(BackgroundConfig {
        poll_interval: POLL,
        agent_run_max_resumes: 0,
        ..Default::default()
    }));
    deps.turn_control =
        Arc::new(TurnControl::new(Duration::from_secs(60)).with_agent_run_limits(limits));
    let deps = Arc::new(deps);
    let launcher = Arc::new(TurnAgentLauncher::new(deps.clone()));
    W {
        pool,
        _g: g,
        deps,
        launcher,
        llm,
        sink,
        ann,
    }
}

async fn world(turns: Vec<Option<Vec<StreamEvent>>>) -> W {
    world_with(turns, AgentRunLimits::default(), FULL).await
}

fn req(principal: PrincipalId, key: Option<&str>, task: &str, approvals: bool) -> ApiStartRequest {
    ApiStartRequest {
        principal,
        idempotency_key: key.map(str::to_string),
        start: ApiStart {
            profile: "general".into(),
            task: task.into(),
            deadline_seconds: None,
            approvals,
            tool_call: None,
            max_iterations: None,
            bound_task: None,
        },
        api_key: None,
    }
}

async fn start(w: &W, key: Option<&str>, task: &str) -> ApiStartOutcome {
    tokio::time::timeout(WAIT, w.launcher.start(req(w.ann, key, task, false)))
        .await
        .expect("a start must not hang")
}

fn run_of(o: ApiStartOutcome) -> ApiRun {
    match o {
        ApiStartOutcome::Started(r) | ApiStartOutcome::Replayed(r) => *r,
        other => panic!("expected a run, got {other:?}"),
    }
}

fn refusal_of(o: ApiStartOutcome) -> ApiRefusal {
    match o {
        ApiStartOutcome::Refused(r) => r,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

async fn count(pool: &PgPool, sql: &str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

async fn tasks(pool: &PgPool) -> i64 {
    count(pool, "SELECT count(*) FROM task").await
}

async fn conversations(pool: &PgPool) -> i64 {
    count(
        pool,
        "SELECT count(*) FROM conversation WHERE channel_instance_id = 'kubeclaw-api'",
    )
    .await
}

async fn run_rows(pool: &PgPool) -> i64 {
    count(pool, "SELECT count(*) FROM agent_run").await
}

async fn start_runs(deps: &Arc<TurnDeps>) {
    tokio::time::timeout(WAIT, agent_pass(deps))
        .await
        .expect("the agent pass must not hang");
}

async fn idle(deps: &TurnDeps) {
    tokio::time::timeout(WAIT, deps.background.wait_agents_idle())
        .await
        .expect("the background runs drain");
}

async fn status_of(pool: &PgPool, id: Uuid) -> String {
    sqlx::query_scalar("SELECT status FROM agent_run WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn deny_rows(pool: &PgPool, resource: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM authz_audit WHERE resource = $1 AND verdict = 'deny' AND via = 'api'",
    )
    .bind(resource)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// `n` running tasks of any source for the user (the shared 20-per-user cap counts them).
async fn fill_running_tasks(w: &W, n: usize) {
    let conv: Uuid = sqlx::query_scalar("INSERT INTO conversation (channel_instance_id, conversation_ref) VALUES ('kubeclaw-api', 'filler') RETURNING id").fetch_one(&w.pool).await.unwrap();
    for i in 0..n {
        let created = store_task::create_task(
            &w.pool,
            &store_task::NewTask {
                scope_from: None,
                budget: None,
                max_running_per_principal: kubeclaw_store::task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
                chain_depth: 0,
                source: "capability",
                id: None,
                global_cap: None,
                capability: "cap",
                external_id: &format!("filler-{i}"),
                principal: w.ann,
                channel_instance: "kubeclaw-api",
                conversation_ref: "filler",
                conversation_id: conv,
                origin_turn_id: "t",
                description: "d",
                deadline_seconds: 3600,
                refuse: None,
                origin_tool: None,
                parent: None,
            },
        )
        .await
        .unwrap();
        assert!(
            matches!(created, store_task::CreateOutcome::Created(_)),
            "{created:?}"
        );
    }
}

// ------------------------------------------------------------------------------------------------ start and finish

#[tokio::test]
async fn a_start_creates_the_rows_runs_to_completion_and_is_never_delivered() {
    let _s = SERIAL.lock().await;
    let w = world(vec![text("REPORT: found it")]).await;
    let before = run_metrics::api_runs_total("started");
    let run = run_of(start(&w, Some("k1"), "find it").await);
    assert_eq!(run_metrics::api_runs_total("started") - before, 1);
    let id = run.row.id;
    assert_eq!(
        id,
        api_run_id(w.ann.0, "k1", "general"),
        "the key makes the id"
    );

    // The run row.
    assert_eq!(
        (
            run.row.status.as_str(),
            run.row.started_by.as_str(),
            run.row.started_via.clone()
        ),
        ("pending", "api", None)
    );
    assert_eq!(
        (
            run.row.mode.as_str(),
            run.row.channel_instance_id.as_str(),
            run.row.conversation_ref.as_str()
        ),
        ("background", "kubeclaw-api", format!("run:{id}").as_str())
    );
    assert_eq!(
        (
            run.row.approval_reachable,
            run.row.run_depth,
            run.row.chain_depth
        ),
        (false, 0, 0)
    );
    assert_eq!(
        (
            run.row.parent_turn_id.as_str(),
            run.row.parent_tool_use_id.as_str()
        ),
        (format!("api:{id}").as_str(), "")
    );
    assert_eq!(run.row.task_text, "find it");
    assert!(
        run.deadline_at.unwrap() > chrono::Utc::now() + chrono::Duration::minutes(59),
        "the profile's default deadline"
    );
    // The task.
    let task = store_task::get_task(&w.pool, TaskId(id))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (
            task.source.as_str(),
            task.capability.as_str(),
            task.channel_instance.as_str()
        ),
        ("agent", "general", "kubeclaw-api")
    );
    assert_eq!(
        (task.external_id.as_str(), task.origin_tool.as_deref()),
        (format!("agent:{id}").as_str(), Some("kubeclaw/start_agent"))
    );
    assert_eq!(task.origin_turn_id, format!("api:{id}"));
    // The conversation: owned by the user, DIRECT, anchored to the system instance, with no messages.
    let (owner, kind): (Uuid, i16) =
        sqlx::query_as("SELECT owner_principal, kind FROM conversation WHERE id = $1")
            .bind(run.row.conversation_id)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!((owner, kind), (w.ann.0, 1));
    assert_eq!(count(&w.pool, "SELECT count(*) FROM message").await, 0);
    // Audited: the API authorization, the profile, and the task creation.
    for resource in ["api:agent_runs", "agent:general"] {
        let n: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource = $1 AND verdict = 'allow' AND via = 'api'").bind(resource).fetch_one(&w.pool).await.unwrap();
        assert_eq!(n, 1, "{resource}");
    }
    let created: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource = $1 AND verdict = 'allow' AND via = 'agent:general'").bind(format!("task:{id}")).fetch_one(&w.pool).await.unwrap();
    assert_eq!(created, 1);
    assert!(w.llm.requests().is_empty(), "a start spends no model call");
    tokio::time::timeout(WAIT, w.deps.background.wake_notified())
        .await
        .expect("the start woke the agent pass");

    // The run executes and completes.
    start_runs(&w.deps).await;
    idle(&w.deps).await;
    assert_eq!(status_of(&w.pool, id).await, "completed");
    let text = store_task::api_result_text(&w.pool, id)
        .await
        .unwrap()
        .expect("the task result");
    assert!(text.contains("REPORT: found it"), "{text}");
    assert_eq!(w.llm.requests().len(), 1);

    // Delivery: the task ends `undeliverable` / `api_run`, with no deny row, no notice, no follow-up turn.
    let denies_before: i64 = count(
        &w.pool,
        "SELECT count(*) FROM authz_audit WHERE verdict = 'deny'",
    )
    .await;
    let outcomes = tokio::time::timeout(WAIT, task_tick_and_wait(&w.deps))
        .await
        .expect("a tick");
    assert_eq!(outcomes, vec![(TaskId(id), DeliveryOutcome::ApiRun)]);
    let (delivery, reason): (String, Option<String>) =
        sqlx::query_as("SELECT delivery_status, delivery_reason FROM task WHERE id = $1")
            .bind(id)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(
        (delivery.as_str(), reason.as_deref()),
        ("undeliverable", Some("api_run"))
    );
    assert_eq!(
        count(
            &w.pool,
            "SELECT count(*) FROM authz_audit WHERE verdict = 'deny'"
        )
        .await,
        denies_before,
        "no deny audit row"
    );
    assert!(
        w.sink.starts().is_empty() && w.sink.ends().is_empty(),
        "nothing was sent to any channel"
    );
    assert_eq!(w.llm.requests().len(), 1, "no follow-up turn ran");
    assert_eq!(count(&w.pool, "SELECT count(*) FROM hook_notice").await, 0);
    // The result stays readable after the delivery branch.
    assert!(store_task::api_result_text(&w.pool, id)
        .await
        .unwrap()
        .unwrap()
        .contains("REPORT"));
    // The delivery branch wrote the run's preview from the stored report, header line dropped.
    let preview: String = sqlx::query_scalar("SELECT result_preview FROM agent_run WHERE id = $1")
        .bind(id)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(preview, "REPORT: found it");
    // A second tick has nothing to do for it.
    assert!(tokio::time::timeout(WAIT, task_tick_and_wait(&w.deps))
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn a_disabled_owner_is_refused_first_with_its_deny_row() {
    let _s = SERIAL.lock().await;
    // The principal-active check precedes the `api_run` branch (spec 10.4): accepted, one `principal_disabled` deny row.
    let w = world(vec![text("done")]).await;
    let id = run_of(start(&w, Some("k"), "t").await).row.id;
    start_runs(&w.deps).await;
    idle(&w.deps).await;
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(w.ann.0)
        .execute(&w.pool)
        .await
        .unwrap();
    tokio::time::timeout(WAIT, task_tick_and_wait(&w.deps))
        .await
        .unwrap();
    let (delivery, reason): (String, Option<String>) =
        sqlx::query_as("SELECT delivery_status, delivery_reason FROM task WHERE id = $1")
            .bind(id)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(
        (delivery.as_str(), reason.as_deref()),
        ("refused", Some("principal_disabled"))
    );
}

// ------------------------------------------------------------------------------------------------ authorization

#[tokio::test]
async fn each_missing_piece_of_the_ceiling_denies_and_all_present_starts() {
    let _s = SERIAL.lock().await;
    let cases = [
        (
            "the user grant is missing",
            Setup {
                user: false,
                ..FULL
            },
        ),
        (
            "the channel binding is missing",
            Setup {
                binding: false,
                ..FULL
            },
        ),
        (
            "ceiling_role is unset (the unverified cap removes everything)",
            Setup {
                ceiling: false,
                ..FULL
            },
        ),
    ];
    for (what, setup) in cases {
        let w = world_with(vec![], AgentRunLimits::default(), setup).await;
        let denied_before = run_metrics::api_runs_total("denied");
        let r = refusal_of(start(&w, Some("k"), "t").await);
        assert_eq!((r.status(), r.code()), (403, "api_not_permitted"), "{what}");
        assert_eq!(
            deny_rows(&w.pool, "api:agent_runs").await,
            1,
            "{what}: the audit row"
        );
        assert_eq!(
            (
                tasks(&w.pool).await,
                conversations(&w.pool).await,
                run_rows(&w.pool).await
            ),
            (0, 0, 0),
            "{what}: nothing written"
        );
        assert_eq!(run_metrics::api_runs_total("denied") - denied_before, 1);
    }
    // The twin: everything in place.
    let w = world(vec![]).await;
    assert!(matches!(
        start(&w, Some("k"), "t").await,
        ApiStartOutcome::Started(_)
    ));
}

#[tokio::test]
async fn an_unavailable_profile_is_one_answer_and_writes_nothing() {
    let _s = SERIAL.lock().await;
    // Unknown, not granted, wrong mode and a disallowed model are the same 403 `agent_not_available`.
    let w = world(vec![]).await;
    let mut unknown = req(w.ann, Some("a"), "t", false);
    unknown.start.profile = "nope".into();
    let mut foreground_only = req(w.ann, Some("b"), "t", false);
    foreground_only.start.profile = "fg".into();
    sqlx::query("INSERT INTO agent_profile (name, description, system_prompt, tools, modes) VALUES ('fg', 'd', 's', '[\"*\"]', 'foreground')").execute(&w.pool).await.unwrap();
    let mut ungranted = req(w.ann, Some("c"), "t", false);
    ungranted.start.profile = "secret".into();
    sqlx::query("INSERT INTO agent_profile (name, description, system_prompt, tools) VALUES ('secret', 'd', 's', '[\"*\"]')").execute(&w.pool).await.unwrap();
    let mut other_model = req(w.ann, Some("d"), "t", false);
    other_model.start.profile = "pricey".into();
    sqlx::query("INSERT INTO agent_profile (name, description, system_prompt, tools, model) VALUES ('pricey', 'd', 's', '[\"*\"]', 'not-allowed-model')").execute(&w.pool).await.unwrap();
    for r in [unknown, foreground_only, ungranted, other_model] {
        let refusal = refusal_of(w.launcher.start(r).await);
        assert_eq!(
            (refusal.status(), refusal.code(), refusal.text().as_str()),
            (403, "agent_not_available", "agent profile not available")
        );
    }
    assert_eq!(
        (
            tasks(&w.pool).await,
            conversations(&w.pool).await,
            run_rows(&w.pool).await
        ),
        (0, 0, 0)
    );
    assert!(
        deny_rows(&w.pool, "agent:secret").await >= 1,
        "a forbidden profile is an audited deny with via api"
    );
    // Twin: the granted profile starts.
    assert!(matches!(
        start(&w, Some("e"), "t").await,
        ApiStartOutcome::Started(_)
    ));
}

#[tokio::test]
async fn a_start_with_a_key_carries_the_key_in_the_run_row_and_a_missing_key_creates_nothing() {
    let _s = SERIAL.lock().await;
    let w = world(vec![]).await;
    // A key that cannot be read (here: not a key of this principal) refuses the start with an internal error; nothing is created.
    let mut ghost = req(w.ann, Some("a"), "t", false);
    ghost.api_key = Some(Uuid::new_v4());
    assert!(matches!(
        w.launcher.start(ghost).await,
        ApiStartOutcome::Internal
    ));
    assert_eq!(
        (
            tasks(&w.pool).await,
            conversations(&w.pool).await,
            run_rows(&w.pool).await
        ),
        (0, 0, 0)
    );
    // Twin: a real key starts, and the very row the insert wrote names it.
    let key = match kubeclaw_store::api_key::create(&w.pool, w.ann.0, "ci", None)
        .await
        .unwrap()
    {
        kubeclaw_store::api_key::CreateOutcome::Created { row, .. } => row.id,
        _ => panic!("key name taken"),
    };
    let mut keyed = req(w.ann, Some("b"), "t", false);
    keyed.api_key = Some(key);
    let run = run_of(w.launcher.start(keyed).await);
    let (kid, kname): (Option<Uuid>, Option<String>) =
        sqlx::query_as("SELECT api_key_id, api_key_name FROM agent_run WHERE id = $1")
            .bind(run.row.id)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!((kid, kname.as_deref()), (Some(key), Some("ci")));
}

#[tokio::test]
async fn a_missing_system_instance_is_unavailable_before_anything_is_authorized() {
    let _s = SERIAL.lock().await;
    let w = world(vec![]).await;
    sqlx::query("DELETE FROM channel_instance WHERE id = 'kubeclaw-api'")
        .execute(&w.pool)
        .await
        .unwrap();
    let before = run_metrics::api_runs_total("unavailable");
    let r = refusal_of(start(&w, Some("k"), "t").await);
    assert_eq!((r.status(), r.code()), (503, "agent_run_api_unavailable"));
    assert_eq!(run_metrics::api_runs_total("unavailable") - before, 1);
    assert_eq!(
        count(
            &w.pool,
            "SELECT count(*) FROM authz_audit WHERE resource = 'api:agent_runs'"
        )
        .await,
        0,
        "no authorization was attempted"
    );
}

// ------------------------------------------------------------------------------------------------ idempotency

#[tokio::test]
async fn a_retry_with_the_key_replays_the_run_and_touches_nothing() {
    let _s = SERIAL.lock().await;
    let w = world(vec![]).await;
    // A task_create bucket with exactly one token: a second charge would refuse the retry.
    sqlx::query("INSERT INTO quota_bucket (principal, channel_instance_id, kind, tokens, capacity, refill_per_second, updated_at) VALUES ($1, NULL, 'task_create', 1, 1, 0, now())")
        .bind(w.ann.0)
        .execute(&w.pool)
        .await
        .unwrap();
    let first = run_of(start(&w, Some("same"), "first task").await);
    let replayed_before = run_metrics::api_runs_total("replayed");
    let again = start(&w, Some("same"), "a different task").await;
    assert!(matches!(again, ApiStartOutcome::Replayed(_)), "{again:?}");
    let again = run_of(again);
    assert_eq!(again.row.id, first.row.id);
    assert_eq!(
        again.row.task_text, "first task",
        "the repeated body is not compared"
    );
    assert_eq!(run_metrics::api_runs_total("replayed") - replayed_before, 1);
    assert_eq!(
        (
            tasks(&w.pool).await,
            conversations(&w.pool).await,
            run_rows(&w.pool).await
        ),
        (1, 1, 1)
    );
    let tokens: f64 =
        sqlx::query_scalar("SELECT tokens::float8 FROM quota_bucket WHERE kind = 'task_create'")
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(tokens, 0.0, "one task_create token in all");
    assert_eq!(
        count(
            &w.pool,
            "SELECT count(*) FROM authz_audit WHERE resource = 'agent:general'"
        )
        .await,
        1,
        "the replay re-ran no admission"
    );
    // Another key and a start without a key are other runs.
    sqlx::query("UPDATE quota_bucket SET tokens = 5, capacity = 5 WHERE kind = 'task_create'")
        .execute(&w.pool)
        .await
        .unwrap();
    let other = run_of(start(&w, Some("other"), "t").await);
    assert_ne!(other.row.id, first.row.id);
    let keyless_a = run_of(start(&w, None, "t").await).row.id;
    let keyless_b = run_of(start(&w, None, "t").await).row.id;
    assert_ne!(keyless_a, keyless_b);
}

#[tokio::test]
async fn concurrent_starts_with_one_key_make_one_run() {
    let _s = SERIAL.lock().await;
    let w = world(vec![]).await;
    let starts: Vec<_> = (0..8).map(|_| start(&w, Some("race"), "t")).collect();
    let outcomes = futures::future::join_all(starts).await;
    let mut started = 0;
    for o in outcomes {
        match o {
            ApiStartOutcome::Started(_) => started += 1,
            ApiStartOutcome::Replayed(r) => assert_eq!(r.row.id, api_run_id(w.ann.0, "race", "general")),
            other => panic!("unexpected outcome {other:?}: the start lock serializes same-key starts, so the others replay"),
        }
    }
    assert_eq!(started, 1, "exactly one start wins");
    assert_eq!(
        (
            tasks(&w.pool).await,
            conversations(&w.pool).await,
            run_rows(&w.pool).await
        ),
        (1, 1, 1),
        "one task, one conversation, one run"
    );
}

#[tokio::test]
async fn a_deleted_run_burns_its_key_and_the_twin_key_still_works() {
    let _s = SERIAL.lock().await;
    let w = world(vec![]).await;
    let run = run_of(start(&w, Some("gone"), "t").await);
    // The run is not terminal yet; end it so the erase mirrors the delete route.
    store_task::cancel_task_system(&w.pool, TaskId(run.row.id), "test")
        .await
        .unwrap();
    kubeclaw_store::conversation::erase_by_id_as(
        &w.pool,
        run.row.conversation_id,
        EraseBy::Api(w.ann.0),
    )
    .await
    .unwrap()
    .expect("erased");
    assert!(matches!(
        agent_run::api_run_state(&w.pool, run.row.id, w.ann.0)
            .await
            .unwrap(),
        ApiRunState::Burned
    ));
    let r = refusal_of(start(&w, Some("gone"), "t").await);
    assert_eq!((r.status(), r.code()), (409, "idempotency_key_used"));
    assert!(
        matches!(
            start(&w, Some("fresh"), "t").await,
            ApiStartOutcome::Started(_)
        ),
        "twin: a new key starts"
    );
}

#[tokio::test]
async fn a_key_is_scoped_to_its_user() {
    let _s = SERIAL.lock().await;
    let w = world(vec![]).await;
    let bob = insert_user(&w.pool, "bob").await;
    grant_api(
        &w.pool,
        bob,
        &ALL,
        Setup {
            ceiling: false,
            ..FULL
        },
    )
    .await;
    let a = run_of(start(&w, Some("shared"), "t").await);
    let b = run_of(w.launcher.start(req(bob, Some("shared"), "t", false)).await);
    assert_ne!(a.row.id, b.row.id);
    assert_eq!((a.row.principal, b.row.principal), (w.ann.0, bob.0));
    assert_eq!(conversations(&w.pool).await, 2);
}

// ------------------------------------------------------------------------------------------------ caps and quotas

#[tokio::test]
async fn the_api_cap_refuses_before_any_row_and_does_not_burn_the_key() {
    let _s = SERIAL.lock().await;
    let limits = AgentRunLimits {
        api_max_per_principal: 2,
        ..AgentRunLimits::default()
    };
    let w = world_with(vec![text("done")], limits, FULL).await;
    let first = run_of(start(&w, Some("a"), "t").await);
    run_of(start(&w, Some("b"), "t").await);
    let capped_before = run_metrics::api_runs_total("capped");
    let r = refusal_of(start(&w, Some("c"), "t").await);
    assert_eq!(
        (r.status(), r.code(), r.text().as_str()),
        (
            429,
            "too_many_runs",
            "too many agent runs are in progress; wait for one to finish"
        )
    );
    assert_eq!(run_metrics::api_runs_total("capped") - capped_before, 1);
    assert_eq!(
        (
            tasks(&w.pool).await,
            conversations(&w.pool).await,
            run_rows(&w.pool).await
        ),
        (2, 2, 2),
        "the refusal wrote no task, conversation or run"
    );
    // The refused key is not burned: once a run finishes the same key starts.
    start_runs(&w.deps).await;
    idle(&w.deps).await;
    assert!(
        ["completed", "failed"].contains(&status_of(&w.pool, first.row.id).await.as_str())
            || count(
                &w.pool,
                "SELECT count(*) FROM agent_run WHERE status IN ('completed','failed')"
            )
            .await
                >= 1
    );
    assert!(
        matches!(start(&w, Some("c"), "t").await, ApiStartOutcome::Started(_)),
        "twin: below the cap the same key starts"
    );
}

#[tokio::test]
async fn the_per_user_and_global_task_caps_refuse_without_a_task_row() {
    let _s = SERIAL.lock().await;
    // 20 running tasks of any source for the user.
    let w = world(vec![]).await;
    fill_running_tasks(&w, 20).await;
    let before = (tasks(&w.pool).await, conversations(&w.pool).await);
    let r = refusal_of(start(&w, Some("k"), "t").await);
    assert_eq!(
        (r.status(), r.code(), r.text().as_str()),
        (
            429,
            "capacity_reached",
            "too many running background tasks (limit 20)"
        )
    );
    assert_eq!(
        (tasks(&w.pool).await, conversations(&w.pool).await),
        before,
        "no born-cancelled task row, no conversation"
    );
    let filler: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM task WHERE external_key LIKE 'filler-%'")
            .fetch_all(&w.pool)
            .await
            .unwrap();
    for id in filler {
        store_task::cancel_task_system(&w.pool, TaskId(id), "test")
            .await
            .unwrap();
    }
    assert!(
        matches!(start(&w, Some("k"), "t").await, ApiStartOutcome::Started(_)),
        "twin: the same key starts once there is room (it was not burned)"
    );

    // The global background cap.
    let limits = AgentRunLimits {
        max_background: 1,
        ..AgentRunLimits::default()
    };
    let w = world_with(vec![], limits, FULL).await;
    run_of(start(&w, Some("one"), "t").await);
    let r = refusal_of(start(&w, Some("two"), "t").await);
    assert_eq!(
        (r.status(), r.code(), r.text().as_str()),
        (
            429,
            "capacity_reached",
            "too many subagents are running; try later"
        )
    );
    assert_eq!((tasks(&w.pool).await, conversations(&w.pool).await), (1, 1));
}

#[tokio::test]
async fn quota_refusals_write_no_task_or_conversation_and_do_not_burn_the_key() {
    let _s = SERIAL.lock().await;
    let w = world(vec![]).await;
    let bucket = |per_user: bool, channel: Option<&'static str>, kind: &'static str| {
        let (pool, ann) = (w.pool.clone(), w.ann.0);
        async move {
            sqlx::query(
                "INSERT INTO quota_bucket (principal, channel_instance_id, kind, tokens, capacity, refill_per_second, updated_at) VALUES ($1, $2, $3, 0, 1, 0, now())",
            )
            .bind(per_user.then_some(ann))
            .bind(channel)
            .bind(kind)
            .execute(&pool)
            .await
            .unwrap();
        }
    };
    let quota_before = run_metrics::api_runs_total("quota");
    // The principal's agent_run bucket, then the CHANNEL's agent_run bucket (no per-user row), then task_create.
    for (per_user, channel, kind) in [
        (true, None, "agent_run"),
        (false, Some("kubeclaw-api"), "agent_run"),
        (true, None, "task_create"),
    ] {
        sqlx::query("DELETE FROM quota_bucket")
            .execute(&w.pool)
            .await
            .unwrap();
        bucket(per_user, channel, kind).await;
        let r = refusal_of(start(&w, Some("q"), "t").await);
        assert_eq!(
            (r.status(), r.code()),
            (429, "quota_exceeded"),
            "{kind} bucket (channel {channel:?})"
        );
        assert!(
            r.text()
                .contains(&format!("quota exceeded for {kind}; retry after")),
            "{}",
            r.text()
        );
        assert_eq!(
            (
                tasks(&w.pool).await,
                conversations(&w.pool).await,
                run_rows(&w.pool).await
            ),
            (0, 0, 0),
            "{kind}: nothing written"
        );
    }
    assert_eq!(run_metrics::api_runs_total("quota") - quota_before, 3);
    // Twin: with the buckets gone the same key (never burned) starts.
    sqlx::query("DELETE FROM quota_bucket")
        .execute(&w.pool)
        .await
        .unwrap();
    assert!(matches!(
        start(&w, Some("q"), "t").await,
        ApiStartOutcome::Started(_)
    ));
}

// ------------------------------------------------------------------------------------------------ failures and races

async fn start_lowered(w: &W, key: &str, max_iterations: u32) -> ApiStartOutcome {
    let mut r = req(w.ann, Some(key), "t", false);
    r.start.max_iterations = Some(max_iterations);
    tokio::time::timeout(WAIT, w.launcher.start(r))
        .await
        .expect("a start must not hang")
}

#[tokio::test]
async fn max_iterations_above_the_profile_is_a_400_that_writes_nothing() {
    let _s = SERIAL.lock().await;
    let w = world(vec![]).await;
    for kind in ["agent_run", "task_create"] {
        sqlx::query("INSERT INTO quota_bucket (principal, channel_instance_id, kind, tokens, capacity, refill_per_second, updated_at) VALUES ($1, NULL, $2, 5, 5, 0, now())")
            .bind(w.ann.0)
            .bind(kind)
            .execute(&w.pool)
            .await
            .unwrap();
    }
    let untouched = bucket_tokens(&w.pool).await;
    let invalid = run_metrics::api_runs_total("invalid");
    // The profile `general` has max_iterations 10 (under the default ceiling 25).
    let r = refusal_of(start_lowered(&w, "k", 11).await);
    assert_eq!(r, ApiRefusal::MaxIterationsAbove);
    assert_eq!(
        (r.status(), r.code(), r.text().as_str()),
        (
            400,
            "invalid_max_iterations",
            "max_iterations is above this profile's limit"
        )
    );
    assert_eq!(run_metrics::api_runs_total("invalid") - invalid, 1);
    assert_eq!(
        (
            tasks(&w.pool).await,
            conversations(&w.pool).await,
            run_rows(&w.pool).await
        ),
        (0, 0, 0),
        "nothing written"
    );
    assert_eq!(
        bucket_tokens(&w.pool).await,
        untouched,
        "no quota token spent"
    );
    // Twin: the same key (never burned) starts with a value within the limit.
    let run = run_of(start_lowered(&w, "k", 2).await);
    assert_eq!(run.row.profile_snapshot["max_iterations"], 2);
}

#[tokio::test]
async fn a_lowered_max_iterations_is_stored_and_ends_the_run_there() {
    let _s = SERIAL.lock().await;
    let w = world(vec![
        tool_call("c1", "plain"),
        tool_call("c2", "plain"),
        tool_call("c3", "plain"),
        text("REPORT"),
    ])
    .await;
    let run = run_of(start_lowered(&w, "k", 2).await);
    assert_eq!(
        run.row.profile_snapshot["max_iterations"], 2,
        "the snapshot is the profile as this run uses it"
    );
    let profile_row: i32 =
        sqlx::query_scalar("SELECT max_iterations FROM agent_profile WHERE name = 'general'")
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(profile_row, 10, "the profile itself is unchanged");
    start_runs(&w.deps).await;
    idle(&w.deps).await;
    let (status, iterations): (String, i32) =
        sqlx::query_as("SELECT status, iterations FROM agent_run WHERE id = $1")
            .bind(run.row.id)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!((status.as_str(), iterations), ("max_iterations", 2));
    let reqs = w.llm.requests();
    assert_eq!(reqs.len(), 3, "two working calls, then the report call");
    let sys = |i: usize| reqs[i].system.clone().unwrap();
    assert!(sys(0).ends_with(&calls_left_note(2).unwrap()), "{}", sys(0));
    assert!(sys(1).ends_with(&calls_left_note(1).unwrap()), "{}", sys(1));
    assert!(reqs[2].tools.is_empty());
}

#[tokio::test]
async fn a_failed_run_insert_removes_the_created_conversation_and_cancels_the_task() {
    let _s = SERIAL.lock().await;
    let w = world(vec![]).await;
    sqlx::query("CREATE FUNCTION refuse_agent_run() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'injected insert fault'; END $$").execute(&w.pool).await.unwrap();
    sqlx::query("CREATE TRIGGER refuse_agent_run BEFORE INSERT ON agent_run FOR EACH ROW EXECUTE FUNCTION refuse_agent_run()").execute(&w.pool).await.unwrap();
    let error_before = run_metrics::api_runs_total("error");
    assert!(matches!(
        start(&w, Some("k"), "t").await,
        ApiStartOutcome::Internal
    ));
    assert_eq!(run_metrics::api_runs_total("error") - error_before, 1);
    assert_eq!(
        conversations(&w.pool).await,
        0,
        "the conversation this request created is gone"
    );
    assert_eq!(count(&w.pool, "SELECT count(*) FROM task WHERE status = 'cancelled' AND cancelled_by = 'system:agent_start_failed'").await, 1);
    assert_eq!(run_rows(&w.pool).await, 0);
}

#[tokio::test]
async fn an_existing_conversation_survives_a_failed_start() {
    let _s = SERIAL.lock().await;
    // The conversation `run:<id>` already exists (an earlier attempt, or the winner of a race): this request did not create it, so it
    // never removes it, even when its own run insert fails.
    let w = world(vec![]).await;
    let id = api_run_id(w.ann.0, "k", "general");
    kubeclaw_store::conversation::create_api_conversation(
        &w.pool,
        "kubeclaw-api",
        &format!("run:{id}"),
        w.ann.0,
    )
    .await
    .unwrap();
    sqlx::query("CREATE FUNCTION refuse_agent_run() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'injected insert fault'; END $$").execute(&w.pool).await.unwrap();
    sqlx::query("CREATE TRIGGER refuse_agent_run BEFORE INSERT ON agent_run FOR EACH ROW EXECUTE FUNCTION refuse_agent_run()").execute(&w.pool).await.unwrap();
    assert!(matches!(
        start(&w, Some("k"), "t").await,
        ApiStartOutcome::Internal
    ));
    assert_eq!(
        conversations(&w.pool).await,
        1,
        "the pre-existing conversation is untouched"
    );
}

/// A task `agent:<id>` with its conversation and no run row: what a start whose process died between `create_task` and the run insert
/// leaves behind. Returns `(id, conversation)`.
async fn dead_start(w: &W, key: &str) -> (Uuid, Uuid) {
    let id = api_run_id(w.ann.0, key, "general");
    let reference = format!("run:{id}");
    let conv = match kubeclaw_store::conversation::create_api_conversation(
        &w.pool,
        "kubeclaw-api",
        &reference,
        w.ann.0,
    )
    .await
    .unwrap()
    {
        kubeclaw_store::conversation::ApiConversation::Created(c) => c,
        other => panic!("{other:?}"),
    };
    store_task::create_task(
        &w.pool,
        &store_task::NewTask {
            scope_from: None,
            budget: None,
            max_running_per_principal: kubeclaw_store::task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
            chain_depth: 0,
            source: "agent",
            id: Some(id),
            global_cap: Some(50),
            capability: "general",
            external_id: &store_task::agent_external_id(id),
            principal: w.ann,
            channel_instance: "kubeclaw-api",
            conversation_ref: &reference,
            conversation_id: conv,
            origin_turn_id: &format!("api:{id}"),
            description: "dead start",
            deadline_seconds: 3600,
            refuse: None,
            origin_tool: Some("kubeclaw/start_agent"),
            parent: None,
        },
    )
    .await
    .unwrap();
    (id, conv)
}

#[tokio::test]
async fn a_burned_key_whose_task_still_runs_with_no_run_is_cancelled_as_the_api() {
    let _s = SERIAL.lock().await;
    // The start lock serializes this user's starts, so a task that runs with no run row cannot belong to a start in flight: its process
    // died mid-start. The key is burned (409) and the dead task is cancelled so it holds no running-task slot to its deadline.
    let w = world(vec![]).await;
    let (id, conv) = dead_start(&w, "dead").await;
    let conflict_before = run_metrics::api_runs_total("conflict");
    let r = refusal_of(start(&w, Some("dead"), "t").await);
    assert_eq!((r.status(), r.code()), (409, "idempotency_key_used"));
    assert_eq!(run_metrics::api_runs_total("conflict") - conflict_before, 1);
    let (status, by): (String, Option<String>) =
        sqlx::query_as("SELECT status, cancelled_by FROM task WHERE id = $1")
            .bind(id)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(
        (status.as_str(), by),
        ("cancelled", Some(format!("api:{}", w.ann.0)))
    );
    assert_eq!(run_rows(&w.pool).await, 0);
    assert_eq!(
        count(
            &w.pool,
            &format!("SELECT count(*) FROM conversation WHERE id = '{conv}'")
        )
        .await,
        1,
        "nothing here removes the conversation"
    );
    // The key stays burned (a second answer is the same 409, nothing more to cancel); a new key starts.
    assert_eq!(
        refusal_of(start(&w, Some("dead"), "t").await).code(),
        "idempotency_key_used"
    );
    assert!(
        matches!(
            start(&w, Some("fresh"), "t").await,
            ApiStartOutcome::Started(_)
        ),
        "twin: a new key starts"
    );
}

#[tokio::test]
async fn a_dead_task_of_another_user_is_not_cancelled_by_a_burned_key_answer() {
    let _s = SERIAL.lock().await;
    // The id includes the principal, so another user's task cannot carry this user's id; a task of the right id owned by someone else
    // (forged here) is refused as a burned key and left alone.
    let w = world(vec![]).await;
    let bob = insert_user(&w.pool, "bob").await;
    let (id, _) = dead_start(&w, "x").await;
    sqlx::query("UPDATE task SET principal = $2 WHERE id = $1")
        .bind(id)
        .bind(bob.0)
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(
        refusal_of(start(&w, Some("x"), "t").await).code(),
        "idempotency_key_used"
    );
    assert_eq!(
        count(
            &w.pool,
            &format!("SELECT count(*) FROM task WHERE id = '{id}' AND status = 'running'")
        )
        .await,
        1
    );
}

#[tokio::test]
async fn concurrent_keyless_starts_respect_the_api_cap_exactly() {
    let _s = SERIAL.lock().await;
    let limits = AgentRunLimits {
        api_max_per_principal: 2,
        ..AgentRunLimits::default()
    };
    let w = world_with(vec![], limits, FULL).await;
    let outcomes = futures::future::join_all((0..10).map(|_| start(&w, None, "t"))).await;
    let (mut started, mut capped) = (0, 0);
    for o in outcomes {
        match o {
            ApiStartOutcome::Started(_) => started += 1,
            ApiStartOutcome::Refused(r) => {
                assert_eq!((r.status(), r.code()), (429, "too_many_runs"));
                capped += 1;
            }
            other => panic!("unexpected outcome {other:?}"),
        }
    }
    assert_eq!(
        (started, capped),
        (2, 8),
        "the start lock makes the cap exact"
    );
    assert_eq!(
        (
            tasks(&w.pool).await,
            conversations(&w.pool).await,
            run_rows(&w.pool).await
        ),
        (2, 2, 2)
    );
}

#[tokio::test]
async fn a_start_that_cannot_get_the_lock_in_time_is_request_in_progress_and_writes_nothing() {
    let _s = SERIAL.lock().await;
    let w = world(vec![]).await;
    // Another holder of this user's start lock (a slow start): the wait is bounded and the answer is the retryable 409.
    let held =
        agent_run::lock_api_start(&w.pool, &w.launcher_gate(), w.ann.0, Duration::from_secs(1))
            .await
            .unwrap()
            .expect("the lock is free");
    // Another user's start is not blocked by it.
    let bob = insert_user(&w.pool, "bob").await;
    grant_api(
        &w.pool,
        bob,
        &ALL,
        Setup {
            ceiling: false,
            ..FULL
        },
    )
    .await;
    assert!(matches!(
        w.launcher.start(req(bob, Some("b"), "t", false)).await,
        ApiStartOutcome::Started(_)
    ));
    let conflict_before = run_metrics::api_runs_total("conflict");
    let began = std::time::Instant::now();
    let r = refusal_of(w.launcher.start(req(w.ann, Some("k"), "t", false)).await);
    assert_eq!((r.status(), r.code()), (409, "request_in_progress"));
    // Another start of the same user is the cause, so the text names no Idempotency-Key (none may have been sent).
    assert!(!r.text().to_lowercase().contains("key"), "{}", r.text());
    assert!(
        began.elapsed() >= Duration::from_secs(9),
        "the wait is about 10 s, not zero: {:?}",
        began.elapsed()
    );
    assert_eq!(run_metrics::api_runs_total("conflict") - conflict_before, 1);
    assert_eq!(
        count(
            &w.pool,
            &format!("SELECT count(*) FROM task WHERE principal = '{}'", w.ann.0)
        )
        .await,
        0
    );
    held.unlock().await;
    assert!(
        matches!(start(&w, Some("k"), "t").await, ApiStartOutcome::Started(_)),
        "twin: once the lock is free the same key starts"
    );
}

#[tokio::test]
async fn a_dropped_start_future_still_leaves_a_whole_run() {
    let _s = SERIAL.lock().await;
    let w = world(vec![]).await;
    // The client goes away a few milliseconds in: the start itself runs detached to its end.
    let dropped = tokio::time::timeout(
        Duration::from_millis(3),
        w.launcher.start(req(w.ann, Some("gone"), "t", false)),
    )
    .await;
    let _ = dropped; // Err(elapsed) normally; a fast start may already have answered, which proves the same end state
    tokio::time::timeout(WAIT, async {
        while run_rows(&w.pool).await == 0 {
            tokio::time::sleep(POLL).await;
        }
    })
    .await
    .expect("the detached start completed");
    assert_eq!(
        (
            tasks(&w.pool).await,
            conversations(&w.pool).await,
            run_rows(&w.pool).await
        ),
        (1, 1, 1),
        "all or nothing: here all"
    );
    let id = api_run_id(w.ann.0, "gone", "general");
    assert_eq!(
        count(
            &w.pool,
            &format!("SELECT count(*) FROM task WHERE id = '{id}' AND status = 'running'")
        )
        .await,
        1,
        "the task was not cancelled"
    );
    assert_eq!(status_of(&w.pool, id).await, "pending");
    // The lock was released by the detached body: this user's next start does not wait.
    let again = tokio::time::timeout(Duration::from_secs(5), start(&w, Some("gone"), "t"))
        .await
        .expect("no lock left held");
    assert!(matches!(again, ApiStartOutcome::Replayed(_)), "{again:?}");
}

#[test]
fn a_lost_running_cap_race_is_a_capacity_429_that_names_the_cap_and_the_new_key() {
    let with_key = lost_cap_refusal(true, 20);
    assert_eq!(
        (
            with_key.status(),
            with_key.code(),
            with_key.metric_outcome()
        ),
        (429, "capacity_reached", "capped")
    );
    assert!(
        with_key.text().contains("limit 20") && with_key.text().contains("new Idempotency-Key"),
        "{}",
        with_key.text()
    );
    let keyless = lost_cap_refusal(false, 20);
    assert_eq!(
        (keyless.status(), keyless.code()),
        (429, "capacity_reached")
    );
    assert!(
        keyless.text().contains("limit 20") && !keyless.text().contains("Idempotency-Key"),
        "{}",
        keyless.text()
    );
}

async fn bucket_tokens(pool: &PgPool) -> Vec<(Option<Uuid>, Option<String>, String, f64)> {
    sqlx::query_as("SELECT principal, channel_instance_id, kind, tokens::float8 FROM quota_bucket ORDER BY kind, principal NULLS LAST, channel_instance_id NULLS LAST")
        .fetch_all(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_capacity_refusal_spends_no_quota_token_and_the_twin_does() {
    let _s = SERIAL.lock().await;
    let w = world(vec![]).await;
    for kind in ["agent_run", "task_create"] {
        for (principal, channel) in [(Some(w.ann.0), None), (None, Some("kubeclaw-api"))] {
            sqlx::query("INSERT INTO quota_bucket (principal, channel_instance_id, kind, tokens, capacity, refill_per_second, updated_at) VALUES ($1, $2, $3, 5, 5, 0, now())")
                .bind(principal)
                .bind(channel)
                .bind(kind)
                .execute(&w.pool)
                .await
                .unwrap();
        }
    }
    let untouched = bucket_tokens(&w.pool).await;
    assert!(
        untouched.iter().all(|r| r.3 == 5.0) && untouched.len() == 4,
        "{untouched:?}"
    );
    fill_running_tasks(&w, 20).await;
    let r = refusal_of(start(&w, Some("k"), "t").await);
    assert_eq!((r.status(), r.code()), (429, "capacity_reached"));
    assert_eq!(
        bucket_tokens(&w.pool).await,
        untouched,
        "no token of any bucket was spent on a refusal that could be seen read-only"
    );
    // The same holds for the global cap.
    let ids: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM task WHERE external_key LIKE 'filler-%'")
            .fetch_all(&w.pool)
            .await
            .unwrap();
    for id in ids {
        store_task::cancel_task_system(&w.pool, TaskId(id), "test")
            .await
            .unwrap();
    }
    // Twin: with room the same key starts and spends one token of each bucket it charges.
    assert!(matches!(
        start(&w, Some("k"), "t").await,
        ApiStartOutcome::Started(_)
    ));
    let after = bucket_tokens(&w.pool).await;
    assert!(
        after.iter().any(|r| r.3 < 5.0),
        "an admitted start spends tokens: {after:?}"
    );
}

#[tokio::test]
async fn an_admin_erase_of_the_user_removes_their_api_runs_and_conversations() {
    let _s = SERIAL.lock().await;
    let w = world(vec![]).await;
    let a = run_of(start(&w, Some("one"), "t").await);
    let b = run_of(start(&w, Some("two"), "t").await);
    let op = insert_user(&w.pool, "op").await;
    let bob = insert_user(&w.pool, "bob").await;
    grant_api(
        &w.pool,
        bob,
        &ALL,
        Setup {
            ceiling: false,
            ..FULL
        },
    )
    .await;
    let bobs = run_of(w.launcher.start(req(bob, Some("one"), "t", false)).await);
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(w.ann.0)
        .execute(&w.pool)
        .await
        .unwrap();
    let deps = kubeclaw_coordinator::principal_erase::EraseDeps {
        pool: w.pool.clone(),
        turns: w.deps.turn_control.clone(),
        jobs: None,
        secret_writer: Arc::new(kubeclaw_coordinator::secrets::writer::UnconfiguredSecretWriter),
        busy_wait: Duration::from_secs(2),
        request_conversation: None,
    };
    let report = kubeclaw_coordinator::principal_erase::erase_principal(
        &deps,
        w.ann,
        kubeclaw_coordinator::principal_erase::EraseActor::Admin(op),
    )
    .await
    .unwrap();
    assert_eq!(report.conversations_erased, 2, "{report:?}");
    for run in [&a, &b] {
        assert_eq!(
            count(
                &w.pool,
                &format!("SELECT count(*) FROM agent_run WHERE id = '{}'", run.row.id)
            )
            .await,
            0
        );
        assert_eq!(
            count(
                &w.pool,
                &format!(
                    "SELECT count(*) FROM conversation WHERE id = '{}'",
                    run.row.conversation_id
                )
            )
            .await,
            0
        );
        // The runs' tasks were cancelled first, and their keys stay burned.
        assert_eq!(
            count(
                &w.pool,
                &format!(
                    "SELECT count(*) FROM task WHERE id = '{}' AND status = 'cancelled'",
                    run.row.id
                )
            )
            .await,
            1
        );
        assert!(matches!(
            agent_run::api_run_state(&w.pool, run.row.id, w.ann.0)
                .await
                .unwrap(),
            ApiRunState::Burned
        ));
    }
    assert_eq!(run_rows(&w.pool).await, 1, "only bob's run is left");
    assert_eq!(
        count(
            &w.pool,
            &format!(
                "SELECT count(*) FROM agent_run WHERE id = '{}'",
                bobs.row.id
            )
        )
        .await,
        1
    );
}

#[tokio::test]
async fn a_channel_usage_budget_on_the_api_channel_refuses_the_run_at_run_time() {
    let _s = SERIAL.lock().await;
    // The budget check runs before each model call of the run (not at start): the start is accepted and the run fails with the budget's
    // text, without a model call. The twin below runs the same task to completion with the budget one token short of used up.
    let w = world(vec![text("done")]).await;
    kubeclaw_store::usage::put_budget(
        &w.pool,
        &kubeclaw_store::usage::BudgetSubject::ChannelInstance(API_CHANNEL_INSTANCE.to_string()),
        kubeclaw_store::usage::Metric::Tokens,
        kubeclaw_store::usage::Period::Day,
        10,
    )
    .await
    .unwrap();
    async fn spend(w: &W, tokens: i64) {
        kubeclaw_store::usage::record(
            &w.pool,
            &kubeclaw_store::usage::Row {
                principal: w.ann.0,
                channel_instance_id: Some(API_CHANNEL_INSTANCE.to_string()),
                conversation_id: None,
                turn_id: None,
                agent_run_id: None,
                source: kubeclaw_store::usage::Source::Gateway,
                via: None,
                model: "test-model".into(),
                input_tokens: tokens,
                cache_creation_tokens: 0,
                cache_read_tokens: 0,
                output_tokens: 0,
                cost_microusd: Some(tokens),
            },
        )
        .await
        .unwrap();
    }
    spend(&w, 9).await;
    let ok = run_of(start(&w, Some("under"), "t").await);
    start_runs(&w.deps).await;
    idle(&w.deps).await;
    assert_eq!(
        status_of(&w.pool, ok.row.id).await,
        "completed",
        "twin: under the budget the run completes"
    );
    spend(&w, 1).await;
    let refused = run_of(start(&w, Some("over"), "t").await);
    start_runs(&w.deps).await;
    idle(&w.deps).await;
    assert_eq!(status_of(&w.pool, refused.row.id).await, "failed");
    let preview: String = sqlx::query_scalar("SELECT result_preview FROM agent_run WHERE id = $1")
        .bind(refused.row.id)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert!(
        preview.starts_with("usage budget reached (channel kubeclaw-api, day); resets at "),
        "{preview}"
    );
    assert_eq!(
        w.llm.requests().len(),
        1,
        "only the run under the budget called the model"
    );
}

#[tokio::test]
async fn an_inactive_owner_is_not_available_and_leaves_nothing() {
    let _s = SERIAL.lock().await;
    let w = world(vec![]).await;
    // Policy refuses a disabled user at step 2 already; the twin of the conversation claim is exercised by the store tests.
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(w.ann.0)
        .execute(&w.pool)
        .await
        .unwrap();
    let r = refusal_of(start(&w, Some("k"), "t").await);
    assert_eq!(r.status(), 403);
    assert_eq!(
        (
            tasks(&w.pool).await,
            conversations(&w.pool).await,
            run_rows(&w.pool).await
        ),
        (0, 0, 0)
    );
}

// ------------------------------------------------------------------------------------------------ approvals, tools and notices

#[tokio::test]
async fn approvals_false_omits_the_gated_tool_and_true_keeps_it() {
    let _s = SERIAL.lock().await;
    let w = world(vec![text("a"), text("b")]).await;
    let off = run_of(w.launcher.start(req(w.ann, Some("off"), "t1", false)).await);
    let on = run_of(w.launcher.start(req(w.ann, Some("on"), "t2", true)).await);
    assert!(!off.row.approval_reachable && on.row.approval_reachable);
    let names = |run: &ApiRun| {
        run.row
            .effective_tools
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect::<Vec<_>>()
    };
    assert!(
        names(&off).contains(&"plain".to_string())
            && !names(&off).contains(&"reg_gated".to_string()),
        "{:?}",
        names(&off)
    );
    assert!(
        names(&on).contains(&"plain".to_string()) && names(&on).contains(&"reg_gated".to_string()),
        "{:?}",
        names(&on)
    );
    assert!(
        !names(&on).contains(&"kubeclaw/run_agent".to_string())
            && !names(&on).contains(&"kubeclaw/start_agent".to_string()),
        "an API run never nests"
    );
    // Executed: the model of each run is offered exactly the stored names.
    start_runs(&w.deps).await;
    idle(&w.deps).await;
    let offered: Vec<Vec<String>> = (0..2).map(|i| w.llm.tool_names(i)).collect();
    assert!(
        offered.iter().any(|n| n.contains(&"reg_gated".to_string()))
            && offered
                .iter()
                .any(|n| !n.contains(&"reg_gated".to_string())),
        "{offered:?}"
    );
    assert!(
        offered.iter().all(|n| !n
            .iter()
            .any(|t| t.starts_with("kubeclaw/") && t.ends_with("_agent"))),
        "{offered:?}"
    );
}

#[tokio::test]
async fn a_parked_api_run_stores_no_channel_notice() {
    let _s = SERIAL.lock().await;
    let w = world(vec![tool_call("g", "reg_gated"), text("never reached")]).await;
    let run = run_of(w.launcher.start(req(w.ann, Some("park"), "go", true)).await);
    start_runs(&w.deps).await;
    idle(&w.deps).await;
    assert_eq!(
        status_of(&w.pool, run.row.id).await,
        "waiting",
        "the run parked on the gated tool"
    );
    let (state, parked, agent_run_id): (String, bool, Option<Uuid>) =
        sqlx::query_as("SELECT state, parked, agent_run_id FROM approval_request")
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(
        (state.as_str(), parked, agent_run_id),
        ("pending", true, Some(run.row.id)),
        "the owner decides on /v1/approvals"
    );
    assert_eq!(
        count(&w.pool, "SELECT count(*) FROM approval_notice").await,
        0,
        "no parked-approval notice for kubeclaw-api (notices are enabled by default)"
    );
    assert_eq!(count(&w.pool, "SELECT count(*) FROM hook_notice").await, 0);
}

#[tokio::test]
async fn hook_notices_of_the_api_channel_are_dropped_and_other_channels_keep_theirs() {
    let _s = SERIAL.lock().await;
    use kubeclaw_coordinator::turn::hooks::Notice;
    use kubeclaw_coordinator::turn::notice::{enqueue_buffered, NoticeBuffer};
    let w = world(vec![]).await;
    let notice = || Notice {
        capability: "guard".into(),
        hook: "kubeclaw/on_tool_result",
        text: "careful".into(),
    };
    let mut ctx = kubeclaw_coordinator::turn::agent::api::api_context(w.ann, Uuid::new_v4());
    let buffer = NoticeBuffer::default();
    buffer.add_at(notice(), (1, 0));
    enqueue_buffered(&w.deps, &ctx, &buffer).await;
    assert_eq!(
        count(&w.pool, "SELECT count(*) FROM hook_notice").await,
        0,
        "no adapter could show it"
    );
    // Twin: the same buffer on an ordinary channel instance is stored.
    common::insert_channel(&w.pool, "chan-a").await;
    ctx.channel_instance = "chan-a".into();
    ctx.conversation_ref = "thread-1".into();
    buffer.add_at(notice(), (1, 0));
    enqueue_buffered(&w.deps, &ctx, &buffer).await;
    assert_eq!(count(&w.pool, "SELECT count(*) FROM hook_notice").await, 1);
}

// ------------------------------------------------------------------------------------------------ nesting, grouping and the synthetic context

#[tokio::test]
async fn an_api_run_does_not_nest_even_when_its_profile_names_run_agent() {
    let _s = SERIAL.lock().await;
    let w = world(vec![]).await;
    sqlx::query(
        "UPDATE agent_profile SET tools = '[\"*\", \"kubeclaw/run_agent\"]' WHERE name = 'general'",
    )
    .execute(&w.pool)
    .await
    .unwrap();
    let run = run_of(start(&w, Some("n"), "t").await);
    assert!(
        !run.row.effective_tools.to_string().contains("run_agent"),
        "{}",
        run.row.effective_tools
    );
}

#[tokio::test]
async fn join_tasks_cannot_group_an_api_task() {
    let _s = SERIAL.lock().await;
    let w = world(vec![]).await;
    let a = run_of(start(&w, Some("a"), "t").await).row.id;
    let b = run_of(start(&w, Some("b"), "t").await).row.id;
    // The caller is ann in an ordinary conversation of an ordinary channel (an API conversation never has a turn).
    common::insert_channel(&w.pool, "chan-a").await;
    let ctx = common::turn_ctx(&w.pool, w.ann, "chan-a", "thread-1").await;
    let join = JoinTasksBuiltin::new(w.pool.clone());
    let err = join
        .call(
            &ctx,
            json!({"task_ids": [a.to_string(), b.to_string()]}),
            CallMeta { group_size: 1 },
        )
        .await
        .expect_err("an API task cannot be grouped");
    assert!(!err.to_string().is_empty());
    assert_eq!(
        count(&w.pool, "SELECT count(*) FROM task_group").await,
        0,
        "no group was created"
    );
}

#[tokio::test]
async fn admission_never_reads_the_conversation_of_its_context() {
    let _s = SERIAL.lock().await;
    use kubeclaw_coordinator::turn::agent::api::api_context;
    use kubeclaw_coordinator::turn::agent::{admit_for_api, ApiAdmit};
    let w = world(vec![]).await;
    let start = ApiStart {
        profile: "general".into(),
        task: "t".into(),
        deadline_seconds: None,
        approvals: true,
        tool_call: None,
        max_iterations: None,
        bound_task: None,
    };
    let mut effective = Vec::new();
    // A nil placeholder (what the starter uses), an unrelated random id and the id of a REAL other conversation admit identically.
    let real: Uuid = sqlx::query_scalar("INSERT INTO conversation (channel_instance_id, conversation_ref) VALUES ('kubeclaw-api', 'unrelated') RETURNING id").fetch_one(&w.pool).await.unwrap();
    for conversation in [Uuid::nil(), Uuid::new_v4(), real] {
        let run_id = Uuid::new_v4();
        let mut ctx = api_context(w.ann, run_id);
        ctx.conversation = kubeclaw_store::conversation::ConversationId(conversation);
        match admit_for_api(&w.deps, &ctx, &start, run_id, None)
            .await
            .unwrap()
        {
            ApiAdmit::Admitted(adm) => {
                assert_eq!(adm.run_id, run_id, "the id comes from the origin");
                assert!(adm.guard.is_none() && adm.attachments.is_empty() && adm.run_depth == 0);
                effective.push(adm.effective.clone());
            }
            other => panic!("{other:?}"),
        }
    }
    assert!(effective.windows(2).all(|p| p[0] == p[1]), "{effective:?}");
    assert_eq!(
        run_rows(&w.pool).await,
        0,
        "admission alone writes no run row"
    );
    assert_eq!(tasks(&w.pool).await, 0);
}

#[test]
fn validate_api_start_is_strict_and_shares_the_model_path_limits() {
    let ok = validate_api_start(
        &json!({"profile": "general", "task": "t", "deadline_secs": 60, "approvals": true}),
    )
    .unwrap();
    assert_eq!(
        (
            ok.profile.as_str(),
            ok.task.as_str(),
            ok.deadline_seconds,
            ok.approvals
        ),
        ("general", "t", Some(60), true)
    );
    assert!(
        !validate_api_start(&json!({"profile": "general", "task": "t"}))
            .unwrap()
            .approvals,
        "approvals defaults to false"
    );
    for (body, needle) in [
        (json!([]), "arguments must be an object"),
        (
            json!({"profile": "general", "task": "t", "attachments": []}),
            "attachments are not supported by this API",
        ),
        (
            json!({"profile": "general", "task": "t", "approvals": "yes"}),
            "approvals must be a boolean",
        ),
        (
            json!({"profile": "general", "task": "t", "extra": 1}),
            "unexpected argument `extra`",
        ),
        (
            json!({"profile": "general", "task": ""}),
            "task must be 1 to 16000 characters",
        ),
        (json!({"task": "t"}), "profile must be a string"),
        (
            json!({"profile": "general", "task": "t", "deadline_secs": 29}),
            "deadline_secs must be an integer from 30 to 86400",
        ),
        (
            json!({"profile": "general", "task": "t", "deadline_secs": 86401}),
            "deadline_secs must be an integer from 30 to 86400",
        ),
    ] {
        let e = validate_api_start(&body).expect_err(&body.to_string());
        assert!(e.contains(needle), "{body}: {e}");
    }
}

// ------------------------------------------------------------------------------------------------ resume

#[tokio::test]
async fn a_second_process_resumes_a_running_api_run() {
    let _s = SERIAL.lock().await;
    // Instance A claims the run and is held in its first model call; A dies (no heartbeat, lease lapsed); instance B on the same database
    // recovers the row and finishes the run under the same `kubeclaw-api` anchors.
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    ensure_api_channel(&pool).await.unwrap();
    let ann = insert_user(&pool, "ann").await;
    grant_api(&pool, ann, &ALL, FULL).await;
    let instance = |llm: Arc<Scripted>, max_resumes: i32| {
        let mut deps = rich_deps(
            pool.clone(),
            llm,
            Arc::new(FakeCapability::new(vec![], HashMap::new())),
            Arc::new(RecordingSink::default()),
        );
        deps.background = Arc::new(BackgroundJobs::new(BackgroundConfig {
            poll_interval: POLL,
            agent_run_lease: LEASE,
            agent_run_max_resumes: max_resumes,
            ..Default::default()
        }));
        Arc::new(deps)
    };
    let llm_a = Scripted::new(vec![None]);
    let a = instance(llm_a.clone(), 2);
    let launcher = TurnAgentLauncher::new(a.clone());
    let run = run_of(launcher.start(req(ann, Some("resume"), "go", false)).await);
    start_runs(&a).await;
    llm_a.wait_requests(1).await;
    assert_eq!(status_of(&pool, run.row.id).await, "running");
    a.background.pause_heartbeat(true);
    a.background.disable_self_stop(true);
    sqlx::query("UPDATE agent_run SET lease_until = now() - interval '1 second' WHERE id = $1")
        .bind(run.row.id)
        .execute(&pool)
        .await
        .unwrap();

    let llm_b = Scripted::new(vec![text("REPORT after resume")]);
    let b = instance(llm_b.clone(), 2);
    start_runs(&b).await;
    idle(&b).await;
    assert_eq!(status_of(&pool, run.row.id).await, "completed");
    assert!(store_task::api_result_text(&pool, run.row.id)
        .await
        .unwrap()
        .unwrap()
        .contains("REPORT after resume"));
    assert_eq!(
        count(&pool, "SELECT resume_count::bigint FROM agent_run").await,
        1
    );
    let still_api: (String, String) =
        sqlx::query_as("SELECT started_by, channel_instance_id FROM agent_run")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(still_api, ("api".to_string(), "kubeclaw-api".to_string()));
}

#[tokio::test]
async fn the_metric_has_every_series_at_zero_in_the_exposition() {
    let _s = SERIAL.lock().await;
    let text = run_metrics::render();
    for outcome in run_metrics::API_OUTCOMES {
        assert!(
            text.contains(&format!(
                "kubeclaw_agent_api_runs_total{{outcome=\"{outcome}\"}} "
            )),
            "{outcome}: {text}"
        );
    }
    assert_eq!(run_metrics::API_OUTCOMES.len(), 9);
    let _ = Value::Null;
}

#[tokio::test]
async fn more_distinct_user_starts_than_gate_permits_all_finish_without_a_500() {
    let _s = SERIAL.lock().await;
    let mut w = world(vec![]).await;
    w.launcher = Arc::new(TurnAgentLauncher::new(w.deps.clone()).with_start_permits(2));
    let mut users = Vec::new();
    for i in 0..12 {
        let u = insert_user(&w.pool, &format!("u{i}")).await;
        grant_api(
            &w.pool,
            u,
            &ALL,
            Setup {
                ceiling: false,
                ..FULL
            },
        )
        .await;
        users.push(u);
    }
    let began = std::time::Instant::now();
    let outcomes = futures::future::join_all(
        users
            .iter()
            .map(|u| w.launcher.start(req(*u, None, "t", false))),
    )
    .await;
    assert!(
        began.elapsed() < Duration::from_secs(20),
        "no pool stall: {:?}",
        began.elapsed()
    );
    for o in outcomes {
        assert!(
            matches!(
                o,
                ApiStartOutcome::Started(_)
                    | ApiStartOutcome::Refused(
                        ApiRefusal::RequestInProgress | ApiRefusal::StartBusy
                    )
            ),
            "{o:?}"
        );
    }
    assert_eq!(
        run_rows(&w.pool).await,
        count(&w.pool, "SELECT count(*) FROM task").await
    );
}

/// S6-1: a user whose starts queue behind their own start lock holds no gate permit while waiting, so with 2 permits another user's
/// start is not delayed by them.
#[tokio::test]
async fn a_user_with_queued_starts_does_not_delay_another_user_when_there_are_two_permits() {
    let _s = SERIAL.lock().await;
    let mut w = world(vec![]).await;
    w.launcher = Arc::new(TurnAgentLauncher::new(w.deps.clone()).with_start_permits(2));
    let bob = insert_user(&w.pool, "bob").await;
    grant_api(
        &w.pool,
        bob,
        &ALL,
        Setup {
            ceiling: false,
            ..FULL
        },
    )
    .await;
    // Ann's advisory lock is held from outside (a slow start elsewhere): her launcher starts all wait for it.
    let held =
        agent_run::lock_api_start(&w.pool, &w.launcher_gate(), w.ann.0, Duration::from_secs(1))
            .await
            .unwrap()
            .expect("the lock is free");
    let ann_starts: Vec<_> = (0..4)
        .map(|i| {
            let launcher = w.launcher.clone();
            let ann = w.ann;
            tokio::spawn(async move {
                launcher
                    .start(req(ann, Some(&format!("a{i}")), "t", false))
                    .await
            })
        })
        .collect();
    tokio::time::sleep(Duration::from_millis(500)).await;
    let began = std::time::Instant::now();
    let b = tokio::time::timeout(
        Duration::from_secs(5),
        w.launcher.start(req(bob, Some("b"), "t", false)),
    )
    .await
    .expect("bob's start must not wait behind ann's queue");
    assert!(matches!(b, ApiStartOutcome::Started(_)), "{b:?}");
    assert!(
        began.elapsed() < Duration::from_secs(3),
        "{:?}",
        began.elapsed()
    );
    held.unlock().await;
    for t in ann_starts {
        let o = tokio::time::timeout(WAIT, t)
            .await
            .expect("ann's start finishes")
            .unwrap();
        assert!(matches!(o, ApiStartOutcome::Started(_)), "{o:?}");
    }
}

#[tokio::test]
async fn a_start_writes_no_deny_row_for_the_agent_tools_it_never_uses() {
    let _s = SERIAL.lock().await;
    // The API owner holds no `kubeclaw/run_agent` or `kubeclaw/start_agent` grant: the start's tool listing must not ask for either.
    let w = world(vec![]).await;
    run_of(start(&w, None, "scan").await);
    assert_eq!(
        count(
            &w.pool,
            "SELECT count(*) FROM authz_audit WHERE verdict = 'deny'"
        )
        .await,
        0,
        "no deny row of any kind for a successful API start"
    );
}
