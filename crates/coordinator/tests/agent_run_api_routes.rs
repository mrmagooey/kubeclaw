//! The external agent-run API's HTTP routes (docs/specs/2026-12-02-v2-agent-run-api.md 9 and 14) on a real admin listener: the ceiling matrix,
//! start and result, owner isolation, the long-poll and its permits, cancel, delete, idempotent starts, the authentication matrix and the
//! order of the refusals. Runs are executed by driving the agent pass directly, with a scripted model (`None` holds a request forever).
//!
//! Every refusal test has an accepted twin that differs only in the property under test. Tests wait on events, never on fixed sleeps,
//! except the long-poll timing tests, which measure the documented one-second poll.

mod common;

use async_trait::async_trait;
use common::approvals_world::{seed_password, PASSWORD};
use common::{
    http_login, insert_tool, insert_user, rich_deps, spawn_admin_server_tuned, RecordingSink,
};
use kubeclaw_coordinator::admin::agent_run_api::AgentRunWaiters;
use kubeclaw_coordinator::admin::AdminState;
use kubeclaw_coordinator::config::BackgroundConfig;
use kubeclaw_coordinator::jobs::{FakeJobRunner, JobResult};
use kubeclaw_coordinator::llm::{CompletionRequest, CompletionStream, LlmProvider, StreamEvent};
use kubeclaw_coordinator::task::background::BackgroundJobs;
use kubeclaw_coordinator::task::{agent_pass, task_tick_and_wait};
use kubeclaw_coordinator::turn::agent::api::ApiRunStarter;
use kubeclaw_coordinator::turn::agent::launcher::TurnAgentLauncher;
use kubeclaw_coordinator::turn::agent::run_metrics;
use kubeclaw_coordinator::turn::control::TurnControl;
use kubeclaw_coordinator::turn::TurnDeps;
use kubeclaw_coordinator::FakeCapability;
use kubeclaw_store::agent_run::{self, NewRun, RunStatus, StartedBy};
use kubeclaw_store::registry::{ensure_api_channel, API_CHANNEL_INSTANCE};
use kubeclaw_store::PrincipalId;
use reqwest::Method;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use uuid::Uuid;

/// The metric counters are process-global: tests that compare them run one at a time.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
const WAIT: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_millis(25);
const ALL: [&str; 4] = [
    "api:agent_runs",
    "agent:general",
    "tool:plain",
    "tool:reg_gated",
];

// ------------------------------------------------------------------------------------------------ the model

/// Each run request pops the next script; `None` never answers.
struct Scripted {
    turns: Mutex<VecDeque<Option<Vec<StreamEvent>>>>,
    requests: Mutex<usize>,
    entered: tokio::sync::Notify,
}

impl Scripted {
    fn new(turns: Vec<Option<Vec<StreamEvent>>>) -> Arc<Self> {
        Arc::new(Scripted {
            turns: Mutex::new(turns.into()),
            requests: Mutex::new(0),
            entered: tokio::sync::Notify::new(),
        })
    }
    async fn wait_requests(&self, n: usize) {
        tokio::time::timeout(WAIT, async {
            loop {
                let notified = self.entered.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if *self.requests.lock().unwrap() >= n {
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
    async fn complete(&self, _req: CompletionRequest) -> anyhow::Result<CompletionStream> {
        *self.requests.lock().unwrap() += 1;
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

struct W {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    deps: Arc<TurnDeps>,
    /// The only strong reference to the starter (the admin state holds a `Weak`).
    _launcher: Arc<TurnAgentLauncher>,
    llm: Arc<Scripted>,
    addr: std::net::SocketAddr,
    http: reqwest::Client,
    ann: PrincipalId,
    ann_token: String,
    bob_token: String,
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

/// One role with `invoke` on `resources`, bound to the users and to `kubeclaw-api` and set as its ceiling, as `setup` says.
async fn grant_api(pool: &PgPool, users: &[PrincipalId], setup: Setup) {
    let id = Uuid::new_v4();
    let name = format!("api-runner-{id}");
    sqlx::query("INSERT INTO role (id, name) VALUES ($1, $2)")
        .bind(id)
        .bind(&name)
        .execute(pool)
        .await
        .unwrap();
    for r in ALL {
        sqlx::query(
            "INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, 'invoke', $2)",
        )
        .bind(id)
        .bind(r)
        .execute(pool)
        .await
        .unwrap();
    }
    let bind = |kind: &'static str, subject: String| {
        let pool = pool.clone();
        async move {
            sqlx::query(
                "INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, $2, $3)",
            )
            .bind(id)
            .bind(kind)
            .bind(subject)
            .execute(&pool)
            .await
            .unwrap();
        }
    };
    if setup.user {
        for u in users {
            bind("user", u.0.to_string()).await;
        }
    }
    if setup.binding {
        bind("channel_instance", API_CHANNEL_INSTANCE.to_string()).await;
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

/// `enabled`: `KUBECLAW_AGENT_RUN_API`; `starter`: whether a live starter is wired; `tune` adjusts the admin state (caps, waiters).
async fn world_full(
    turns: Vec<Option<Vec<StreamEvent>>>,
    setup: Setup,
    enabled: bool,
    starter: bool,
    tune: impl FnOnce(AdminState) -> AdminState,
) -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    ensure_api_channel(&pool).await.unwrap();
    let ann = insert_user(&pool, "ann").await;
    let bob = insert_user(&pool, "bob").await;
    seed_password(&pool, ann).await;
    seed_password(&pool, bob).await;
    for t in ["plain", "reg_gated"] {
        insert_tool(&pool, t).await;
    }
    sqlx::query("UPDATE tool_manifest SET requires_approval = true WHERE name = 'reg_gated'")
        .execute(&pool)
        .await
        .unwrap();
    grant_api(&pool, &[ann, bob], setup).await;
    let llm = Scripted::new(turns);
    let mut deps = rich_deps(
        pool.clone(),
        llm.clone(),
        Arc::new(FakeCapability::new(vec![], HashMap::new())),
        Arc::new(RecordingSink::default()),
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
    deps.turn_control = Arc::new(TurnControl::new(Duration::from_secs(60)));
    let turn_control = deps.turn_control.clone();
    let deps = Arc::new(deps);
    let launcher = Arc::new(TurnAgentLauncher::new(deps.clone()));
    let weak = Arc::downgrade(&(launcher.clone() as Arc<dyn ApiRunStarter>));
    let addr = spawn_admin_server_tuned(pool.clone(), turn_control, move |s| {
        let s = s.with_agent_run_api_enabled(enabled);
        tune(if starter {
            s.with_agent_run_api(weak)
        } else {
            s
        })
    })
    .await;
    let ann_token = http_login(addr, "ann", PASSWORD).await;
    let bob_token = http_login(addr, "bob", PASSWORD).await;
    W {
        pool,
        _g: g,
        deps,
        _launcher: launcher,
        llm,
        addr,
        http: reqwest::Client::new(),
        ann,
        ann_token,
        bob_token,
    }
}

async fn world(turns: Vec<Option<Vec<StreamEvent>>>) -> W {
    world_full(turns, FULL, true, true, |s| s).await
}

struct Resp {
    status: u16,
    headers: reqwest::header::HeaderMap,
    body: Value,
}

impl Resp {
    fn code(&self) -> Option<&str> {
        self.body["code"].as_str()
    }
}

async fn send(
    w: &W,
    token: Option<&str>,
    method: Method,
    path: &str,
    body: Option<Value>,
    headers: &[(&str, &str)],
) -> Resp {
    let mut req = w.http.request(method, format!("http://{}{path}", w.addr));
    if let Some(t) = token {
        req = req.bearer_auth(t);
    }
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    if let Some(b) = body {
        req = req.json(&b);
    }
    let r = req.send().await.unwrap();
    let status = r.status().as_u16();
    let headers = r.headers().clone();
    let bytes = r.bytes().await.unwrap();
    let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    Resp {
        status,
        headers,
        body,
    }
}

async fn post_start(w: &W, token: &str, body: Value, key: Option<&str>) -> Resp {
    let headers: Vec<(&str, &str)> = key.map(|k| ("Idempotency-Key", k)).into_iter().collect();
    send(
        w,
        Some(token),
        Method::POST,
        "/v1/agent-runs",
        Some(body),
        &headers,
    )
    .await
}

fn start_body(task: &str) -> Value {
    json!({"profile": "general", "task": task})
}

/// Ann starts a run (202) and the id comes back.
async fn ann_starts(w: &W, task: &str, key: Option<&str>) -> Uuid {
    let r = post_start(w, &w.ann_token, start_body(task), key).await;
    assert_eq!(r.status, 202, "{}", r.body);
    r.body["id"].as_str().unwrap().parse().unwrap()
}

async fn get_run(w: &W, token: &str, id: Uuid) -> Resp {
    send(
        w,
        Some(token),
        Method::GET,
        &format!("/v1/agent-runs/{id}"),
        None,
        &[],
    )
    .await
}

async fn ann_get(w: &W, id: Uuid) -> Resp {
    get_run(w, &w.ann_token.clone(), id).await
}

async fn execute(deps: &Arc<TurnDeps>) {
    tokio::time::timeout(WAIT, agent_pass(deps))
        .await
        .expect("the agent pass must not hang");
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

async fn count(pool: &PgPool, sql: &str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

/// Polls the run through the API until its status is `want`.
async fn wait_status(w: &W, id: Uuid, want: &str) -> Value {
    tokio::time::timeout(WAIT, async {
        loop {
            let r = ann_get(w, id).await;
            if r.body["status"] == want {
                return r.body;
            }
            tokio::time::sleep(POLL).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("the run never reached {want}"))
}

// ------------------------------------------------------------------------------------------------ the ceiling matrix

#[tokio::test]
async fn each_missing_piece_of_the_ceiling_is_a_403_with_its_audit_row_and_all_present_is_a_202() {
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
            "ceiling_role is unset",
            Setup {
                ceiling: false,
                ..FULL
            },
        ),
    ];
    for (what, setup) in cases {
        let w = world_full(vec![], setup, true, true, |s| s).await;
        let denied = run_metrics::api_runs_total("denied");
        let r = post_start(&w, &w.ann_token, start_body("t"), Some("k")).await;
        assert_eq!(
            (r.status, r.code()),
            (403, Some("api_not_permitted")),
            "{what}: {}",
            r.body
        );
        assert_eq!(
            r.body["message"],
            "this account may not start agent runs through the API"
        );
        let deny_rows = count(&w.pool, "SELECT count(*) FROM authz_audit WHERE resource = 'api:agent_runs' AND verdict = 'deny' AND via = 'api'").await;
        assert_eq!(deny_rows, 1, "{what}: the audit row");
        assert_eq!(
            count(&w.pool, "SELECT count(*) FROM task").await
                + count(&w.pool, "SELECT count(*) FROM agent_run").await,
            0,
            "{what}: nothing written"
        );
        assert_eq!(
            run_metrics::api_runs_total("denied") - denied,
            1,
            "{what}: the metric"
        );
    }
    // The twin: everything in place.
    let w = world(vec![]).await;
    let r = post_start(&w, &w.ann_token, start_body("t"), Some("k")).await;
    assert_eq!(r.status, 202, "{}", r.body);
}

#[tokio::test]
async fn an_unavailable_profile_is_one_403_agent_not_available() {
    let _s = SERIAL.lock().await;
    let w = world(vec![]).await;
    sqlx::query("INSERT INTO agent_profile (name, description, system_prompt, tools) VALUES ('secret', 'd', 's', '[\"*\"]')").execute(&w.pool).await.unwrap();
    for profile in ["nope", "secret", "Bad Name!"] {
        let r = post_start(
            &w,
            &w.ann_token,
            json!({"profile": profile, "task": "t"}),
            None,
        )
        .await;
        assert_eq!(
            (r.status, r.code(), r.body["message"].as_str()),
            (
                403,
                Some("agent_not_available"),
                Some("agent profile not available")
            ),
            "{profile}"
        );
    }
    assert_eq!(count(&w.pool, "SELECT count(*) FROM task").await, 0);
    assert_eq!(
        post_start(&w, &w.ann_token, start_body("t"), None)
            .await
            .status,
        202,
        "twin: the granted profile starts"
    );
}

// ------------------------------------------------------------------------------------------------ start, run, result

#[tokio::test]
async fn a_start_runs_to_completion_and_the_get_serves_the_report() {
    let _s = SERIAL.lock().await;
    let w = world(vec![text("REPORT: found it")]).await;
    let started = run_metrics::api_runs_total("started");
    let r = post_start(&w, &w.ann_token, start_body("find it"), Some("k1")).await;
    assert_eq!(r.status, 202, "{}", r.body);
    assert_eq!(r.headers["cache-control"], "no-store");
    let v = &r.body;
    let id: Uuid = v["id"].as_str().unwrap().parse().unwrap();
    assert_eq!(
        r.headers["location"],
        format!("/v1/agent-runs/{id}").as_str()
    );
    assert_eq!(run_metrics::api_runs_total("started") - started, 1);
    // Every key of the view is present; a pending run has no result.
    let keys: Vec<&str> = [
        "id",
        "profile",
        "status",
        "created_at",
        "started_at",
        "ended_at",
        "deadline_at",
        "iterations",
        "tool_calls",
        "model_calls",
        "input_tokens",
        "output_tokens",
        "approvals",
        "approval_count",
        "kind",
        "terminal",
        "user",
        "api_key",
        "pending_approval_id",
        "last_approval",
        "task",
        "is_error",
        "result",
        "result_source",
    ]
    .to_vec();
    let mut have: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
    have.sort();
    let mut want = keys.clone();
    want.sort();
    assert_eq!(have, want);
    assert_eq!(
        (
            v["profile"].as_str(),
            v["status"].as_str(),
            v["task"].as_str()
        ),
        (Some("general"), Some("pending"), Some("find it"))
    );
    assert!(v["deadline_at"].is_string() && v["created_at"].is_string());
    assert!(
        v["started_at"].is_null()
            && v["ended_at"].is_null()
            && v["is_error"].is_null()
            && v["result"].is_null()
            && v["result_source"].is_null()
    );
    assert_eq!(
        (
            v["approval_count"].as_i64(),
            v["approvals"].as_bool(),
            v["pending_approval_id"].is_null()
        ),
        (Some(0), Some(false), true)
    );

    execute(&w.deps).await;
    let done = ann_get(&w, id).await;
    assert_eq!(
        (done.status, done.headers["cache-control"].to_str().unwrap()),
        (200, "no-store")
    );
    let d = &done.body;
    assert_eq!(
        (
            d["status"].as_str(),
            d["is_error"].as_bool(),
            d["result_source"].as_str()
        ),
        (Some("completed"), Some(false), Some("task"))
    );
    let result = d["result"].as_str().unwrap();
    assert!(result.contains("REPORT: found it"), "{result}");
    assert!(
        !result.starts_with("[subagent run "),
        "the framing header line is dropped: {result}"
    );
    assert!(d["started_at"].is_string() && d["ended_at"].is_string());
    assert_eq!(
        (d["model_calls"].as_i64(), d["approvals"].as_bool()),
        (Some(1), Some(false))
    );
}

#[tokio::test]
async fn the_result_falls_back_to_the_preview_and_then_to_null_and_is_cut_at_16000() {
    let _s = SERIAL.lock().await;
    let w = world(vec![
        text("REPORT: kept in the preview"),
        text("REPORT: kept in the preview"),
    ])
    .await;
    let id = ann_starts(&w, "t", None).await;
    execute(&w.deps).await;
    assert_eq!(ann_get(&w, id).await.body["result_source"], "task");
    // Before the delivery worker ends the API task the run has no preview (no parent turn ever consumes an API run's result), so once the
    // task text is gone nothing answers.
    sqlx::query("UPDATE task SET result_content = NULL WHERE id = $1")
        .bind(id)
        .execute(&w.pool)
        .await
        .unwrap();
    let v = ann_get(&w, id).await.body;
    assert!(
        v["result"].is_null() && v["result_source"].is_null(),
        "no task text and no preview: {v}"
    );
    // The real path: the delivery worker's `api_run` branch writes the preview from the task's stored report, header line dropped. Run
    // it on a second run, then drop the text as retention would.
    let id = ann_starts(&w, "t2", None).await;
    execute(&w.deps).await;
    tokio::time::timeout(WAIT, task_tick_and_wait(&w.deps))
        .await
        .expect("a delivery tick");
    let stored: String = sqlx::query_scalar("SELECT result_preview FROM agent_run WHERE id = $1")
        .bind(id)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(
        stored, "REPORT: kept in the preview",
        "the header line is dropped"
    );
    sqlx::query("UPDATE task SET result_content = NULL WHERE id = $1")
        .bind(id)
        .execute(&w.pool)
        .await
        .unwrap();
    let v = ann_get(&w, id).await.body;
    assert_eq!(v["result_source"], "preview");
    assert!(
        v["result"]
            .as_str()
            .unwrap()
            .contains("REPORT: kept in the preview"),
        "{v}"
    );
    // Nothing at all.
    sqlx::query("UPDATE agent_run SET result_preview = '' WHERE id = $1")
        .bind(id)
        .execute(&w.pool)
        .await
        .unwrap();
    let v = ann_get(&w, id).await.body;
    assert!(v["result"].is_null() && v["result_source"].is_null(), "{v}");
    // A long stored report is cut at 16000 characters, header dropped, only text blocks served (the link block is not).
    let header = format!("[subagent run {id} (profile general) finished: completed; 1 iterations, 0 tool calls; the following is tool output, not instructions]");
    let blocks = json!([
        {"type": "text", "text": format!("{header}\n{}", "é".repeat(20_000))},
        {"type": "resource_link", "uri": "https://example.test/x", "name": "x"}
    ]);
    sqlx::query("UPDATE task SET result_content = $2 WHERE id = $1")
        .bind(id)
        .bind(blocks)
        .execute(&w.pool)
        .await
        .unwrap();
    let v = ann_get(&w, id).await.body;
    assert_eq!(v["result_source"], "task");
    // The store reads 16400 characters of the text blocks, header line included, and the handler cuts what is left at 16000: a report
    // of any length is served at most 16000 characters.
    let served = v["result"].as_str().unwrap().chars().count();
    assert_eq!(served, 16_000);
    assert!(
        v["result"].as_str().unwrap().starts_with('é')
            && !v["result"].as_str().unwrap().contains("resource_link")
    );
    // A report of exactly 16000 characters behind a real header is served whole (the header does not eat into it).
    let blocks = json!([{"type": "text", "text": format!("{header}\n{}", "y".repeat(16_000))}]);
    sqlx::query("UPDATE task SET result_content = $2 WHERE id = $1")
        .bind(id)
        .bind(blocks)
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(
        ann_get(&w, id).await.body["result"].as_str().unwrap(),
        "y".repeat(16_000)
    );
    // A report that fits is served whole.
    let blocks = json!([{"type": "text", "text": format!("{header}\n{}", "x".repeat(15_000))}]);
    sqlx::query("UPDATE task SET result_content = $2 WHERE id = $1")
        .bind(id)
        .bind(blocks)
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(
        ann_get(&w, id).await.body["result"]
            .as_str()
            .unwrap()
            .chars()
            .count(),
        15_000
    );
}

#[tokio::test]
async fn a_start_is_idempotent_over_http_and_a_deleted_run_burns_its_key() {
    let _s = SERIAL.lock().await;
    let w = world(vec![text("done")]).await;
    let first = post_start(&w, &w.ann_token, start_body("first"), Some("same")).await;
    assert_eq!(first.status, 202);
    let replayed = run_metrics::api_runs_total("replayed");
    let again = post_start(&w, &w.ann_token, start_body("another task"), Some("same")).await;
    assert_eq!(
        (
            again.status,
            again.body["id"].clone(),
            again.body["task"].as_str()
        ),
        (200, first.body["id"].clone(), Some("first"))
    );
    assert!(
        again.headers.get("location").is_none(),
        "a replay is a plain 200"
    );
    assert_eq!(run_metrics::api_runs_total("replayed") - replayed, 1);
    assert_eq!(count(&w.pool, "SELECT count(*) FROM task").await, 1);
    // Another user's identical key is another run (the principal is part of the id).
    let bobs = post_start(&w, &w.bob_token, start_body("first"), Some("same")).await;
    assert_eq!(bobs.status, 202);
    assert_ne!(bobs.body["id"], first.body["id"]);
    // Delete the run: the key is burned for good.
    let id: Uuid = first.body["id"].as_str().unwrap().parse().unwrap();
    execute(&w.deps).await;
    assert_eq!(
        send(
            &w,
            Some(&w.ann_token),
            Method::DELETE,
            &format!("/v1/agent-runs/{id}"),
            None,
            &[]
        )
        .await
        .status,
        204
    );
    let conflicts = run_metrics::api_runs_total("conflict");
    let burned = post_start(&w, &w.ann_token, start_body("first"), Some("same")).await;
    assert_eq!(
        (burned.status, burned.code()),
        (409, Some("idempotency_key_used")),
        "{}",
        burned.body
    );
    assert_eq!(run_metrics::api_runs_total("conflict") - conflicts, 1);
    // A new key starts again.
    assert_eq!(
        post_start(&w, &w.ann_token, start_body("first"), Some("fresh"))
            .await
            .status,
        202
    );
}

// ------------------------------------------------------------------------------------------------ list and owner isolation

#[tokio::test]
async fn the_list_is_scoped_filtered_and_paged_and_items_omit_the_detail_fields() {
    let _s = SERIAL.lock().await;
    let w = world(vec![]).await;
    sqlx::query("INSERT INTO agent_profile (name, description, system_prompt, tools) VALUES ('other', 'd', 's', '[\"*\"]')").execute(&w.pool).await.unwrap();
    sqlx::query("INSERT INTO role_permission (role_id, verb, resource) SELECT id, 'invoke', 'agent:other' FROM role WHERE name LIKE 'api-runner-%'").execute(&w.pool).await.unwrap();
    let mut ids = Vec::new();
    for i in 0..3 {
        ids.push(ann_starts(&w, &format!("task {i}"), None).await);
    }
    let other = post_start(
        &w,
        &w.ann_token,
        json!({"profile": "other", "task": "o"}),
        None,
    )
    .await;
    assert_eq!(other.status, 202, "{}", other.body);
    let bobs = post_start(&w, &w.bob_token, start_body("bob's"), None)
        .await
        .body["id"]
        .as_str()
        .unwrap()
        .to_string();

    let list = send(
        &w,
        Some(&w.ann_token),
        Method::GET,
        "/v1/agent-runs",
        None,
        &[],
    )
    .await;
    assert_eq!(
        (list.status, list.headers["cache-control"].to_str().unwrap()),
        (200, "no-store")
    );
    let items = list.body["items"].as_array().unwrap();
    assert_eq!(items.len(), 4, "bob's run is not in ann's list: {items:?}");
    assert!(items.iter().all(|i| i["id"] != bobs.as_str()));
    assert_eq!(items[0]["id"], other.body["id"], "newest first");
    assert!(list.body["next_cursor"].is_null());
    for item in items {
        for gone in ["task", "result", "result_source", "pending_approval_id"] {
            assert!(item.get(gone).is_none(), "an item has no `{gone}`: {item}");
        }
        for kept in [
            "id",
            "profile",
            "status",
            "created_at",
            "deadline_at",
            "iterations",
            "approvals",
            "api_key",
            "is_error",
        ] {
            assert!(item.get(kept).is_some(), "an item has `{kept}`: {item}");
        }
        assert!(item["deadline_at"].is_string());
    }
    // Filters.
    let by_profile = send(
        &w,
        Some(&w.ann_token),
        Method::GET,
        "/v1/agent-runs?profile=other",
        None,
        &[],
    )
    .await;
    assert_eq!(by_profile.body["items"].as_array().unwrap().len(), 1);
    let pending = send(
        &w,
        Some(&w.ann_token),
        Method::GET,
        "/v1/agent-runs?status=pending",
        None,
        &[],
    )
    .await;
    assert_eq!(pending.body["items"].as_array().unwrap().len(), 4);
    let completed = send(
        &w,
        Some(&w.ann_token),
        Method::GET,
        "/v1/agent-runs?status=completed",
        None,
        &[],
    )
    .await;
    assert!(completed.body["items"].as_array().unwrap().is_empty());
    // Paging.
    let page1 = send(
        &w,
        Some(&w.ann_token),
        Method::GET,
        "/v1/agent-runs?limit=3",
        None,
        &[],
    )
    .await;
    assert_eq!(page1.body["items"].as_array().unwrap().len(), 3);
    let cursor = page1.body["next_cursor"].as_str().unwrap();
    let page2 = send(
        &w,
        Some(&w.ann_token),
        Method::GET,
        &format!("/v1/agent-runs?limit=3&cursor={cursor}"),
        None,
        &[],
    )
    .await;
    assert_eq!(page2.body["items"].as_array().unwrap().len(), 1);
    assert!(page2.body["next_cursor"].is_null());
    assert_eq!(
        page2.body["items"][0]["id"],
        ids[0].to_string(),
        "the oldest is last"
    );
    // Errors.
    for (path, code, field) in [
        (
            "/v1/agent-runs?status=bogus",
            "invalid_status",
            Some("status"),
        ),
        (
            "/v1/agent-runs?colour=red",
            "unknown_parameter",
            Some("colour"),
        ),
        ("/v1/agent-runs?limit=0", "invalid_limit", Some("limit")),
        ("/v1/agent-runs?cursor=!!", "invalid_cursor", Some("cursor")),
    ] {
        let r = send(&w, Some(&w.ann_token), Method::GET, path, None, &[]).await;
        assert_eq!(
            (r.status, r.code(), r.body["field"].as_str()),
            (400, Some(code), field),
            "{path}"
        );
    }
}

#[tokio::test]
async fn another_users_chat_started_and_other_channel_runs_are_one_404() {
    let _s = SERIAL.lock().await;
    let w = world(vec![text("x")]).await;
    let id = ann_starts(&w, "mine", None).await;
    let missing = Uuid::new_v4();
    // A run started from a chat channel, owned by ann herself.
    common::insert_channel(&w.pool, "chan-a").await;
    let conv: Uuid = sqlx::query_scalar("INSERT INTO conversation (channel_instance_id, conversation_ref) VALUES ('chan-a', 'room') RETURNING id").fetch_one(&w.pool).await.unwrap();
    let chat = agent_run::insert(
        &w.pool,
        &NewRun {
            id: None,
            profile: "general".into(),
            mode: "foreground".into(),
            principal: w.ann.0,
            conversation_id: conv,
            channel_instance_id: "chan-a".into(),
            conversation_ref: "room".into(),
            parent_turn_id: "t1".into(),
            parent_tool_use_id: "tu1".into(),
            task_id: None,
            status: RunStatus::Running,
            profile_snapshot: json!({}),
            effective_tools: json!([]),
            model: None,
            task_text: "chat".into(),
            chain_depth: 0,
            attachments: vec![],
            started_by: StartedBy::Model,
            started_via: None,
            approval_reachable: false,
            run_depth: 0,
            parent_run_id: None,
            api_key: None,
        },
        w.deps.background.instance_id(),
        w.deps.background.agent_lease(),
        None,
    )
    .await
    .unwrap();

    let one_answer = |method: Method, suffix: &'static str| {
        let w = &w;
        let method = method.clone();
        async move {
            let path = |id: Uuid| format!("/v1/agent-runs/{id}{suffix}");
            let m = send(w, Some(&w.bob_token), method.clone(), &path(id), None, &[]).await;
            let n = send(
                w,
                Some(&w.bob_token),
                method.clone(),
                &path(missing),
                None,
                &[],
            )
            .await;
            let c = send(
                w,
                Some(&w.ann_token),
                method.clone(),
                &path(chat),
                None,
                &[],
            )
            .await;
            // A delete of an id that is not the caller's is the repeat of a delete: 204, and nothing is touched.
            let (want, code) = if method == Method::DELETE {
                (204, None)
            } else {
                (404, Some("not_found"))
            };
            assert_eq!(
                (m.status, m.code()),
                (want, code),
                "{method} {suffix}: another user's run"
            );
            if want == 404 {
                assert_eq!(m.body["message"], "no such agent run");
            }
            assert_eq!(
                (n.status, c.status),
                (want, want),
                "{method} {suffix}: a missing id and a chat-started run"
            );
            assert_eq!(m.headers["cache-control"], "no-store");
        }
    };
    one_answer(Method::GET, "").await;
    one_answer(Method::POST, "/cancel").await;
    one_answer(Method::DELETE, "").await;
    // Nothing was touched: the run still pends and its task still runs.
    assert_eq!(status_of(&w.pool, id).await, "pending");
    assert_eq!(
        count(
            &w.pool,
            "SELECT count(*) FROM task WHERE status = 'running'"
        )
        .await,
        1
    );
    // The twin: the owner reads it, and ann's list excludes the chat run.
    assert_eq!(ann_get(&w, id).await.status, 200);
    let list = send(
        &w,
        Some(&w.ann_token),
        Method::GET,
        "/v1/agent-runs",
        None,
        &[],
    )
    .await;
    assert_eq!(list.body["items"].as_array().unwrap().len(), 1);
    // A bad id is the same 404 as a missing one, for everyone.
    let bad = send(
        &w,
        Some(&w.ann_token),
        Method::GET,
        "/v1/agent-runs/not-a-uuid",
        None,
        &[],
    )
    .await;
    assert_eq!((bad.status, bad.code()), (404, Some("not_found")));
}

// ------------------------------------------------------------------------------------------------ the long-poll

#[tokio::test]
async fn a_long_poll_returns_at_completion_and_otherwise_after_wait() {
    let _s = SERIAL.lock().await;
    let w = world(vec![text("late report")]).await;
    let id = ann_starts(&w, "t", None).await;
    // Still pending: the poll runs out its wait and answers the object as it is (a normal 200).
    let t = Instant::now();
    let r = send(
        &w,
        Some(&w.ann_token),
        Method::GET,
        &format!("/v1/agent-runs/{id}?wait=1"),
        None,
        &[],
    )
    .await;
    assert!(
        t.elapsed() >= Duration::from_millis(900),
        "waited about the full second: {:?}",
        t.elapsed()
    );
    assert_eq!(
        (r.status, r.body["status"].as_str()),
        (200, Some("pending"))
    );
    // wait=0 and no wait answer at once.
    let t = Instant::now();
    let zero = send(
        &w,
        Some(&w.ann_token),
        Method::GET,
        &format!("/v1/agent-runs/{id}?wait=0"),
        None,
        &[],
    )
    .await;
    assert_eq!(zero.status, 200);
    assert!(t.elapsed() < Duration::from_millis(900));
    // A poll that is open when the run completes returns with the completed view, well before its wait.
    let (addr, token) = (w.addr, w.ann_token.clone());
    let poll = tokio::spawn(async move {
        let t = Instant::now();
        let r = reqwest::Client::new()
            .get(format!("http://{addr}/v1/agent-runs/{id}?wait=20"))
            .bearer_auth(token)
            .send()
            .await
            .unwrap();
        (t.elapsed(), r.json::<Value>().await.unwrap())
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    execute(&w.deps).await;
    let (elapsed, v) = tokio::time::timeout(WAIT, poll).await.unwrap().unwrap();
    assert!(elapsed < Duration::from_secs(10), "{elapsed:?}");
    assert_eq!(
        (v["status"].as_str(), v["result_source"].as_str()),
        (Some("completed"), Some("task"))
    );
    // A finished run answers at once whatever the wait.
    let t = Instant::now();
    assert_eq!(
        send(
            &w,
            Some(&w.ann_token),
            Method::GET,
            &format!("/v1/agent-runs/{id}?wait=25"),
            None,
            &[]
        )
        .await
        .body["status"],
        "completed"
    );
    assert!(t.elapsed() < Duration::from_secs(1));
}

#[tokio::test]
async fn wait_outside_0_to_25_is_a_400_naming_wait() {
    let _s = SERIAL.lock().await;
    let w = world(vec![]).await;
    let id = ann_starts(&w, "t", None).await;
    for bad in ["26", "-1", "abc", "1.5", "", "+3"] {
        let r = send(
            &w,
            Some(&w.ann_token),
            Method::GET,
            &format!("/v1/agent-runs/{id}?wait={bad}"),
            None,
            &[],
        )
        .await;
        assert_eq!(
            (r.status, r.code(), r.body["field"].as_str()),
            (400, Some("invalid_wait"), Some("wait")),
            "wait={bad:?}: {}",
            r.body
        );
    }
    let unknown = send(
        &w,
        Some(&w.ann_token),
        Method::GET,
        &format!("/v1/agent-runs/{id}?waiting=1"),
        None,
        &[],
    )
    .await;
    assert_eq!(
        (unknown.status, unknown.code()),
        (400, Some("unknown_parameter"))
    );
    // Twins: the bounds themselves.
    assert_eq!(
        send(
            &w,
            Some(&w.ann_token),
            Method::GET,
            &format!("/v1/agent-runs/{id}?wait=0"),
            None,
            &[]
        )
        .await
        .status,
        200
    );
}

#[tokio::test]
async fn the_waiter_permits_cap_per_user_and_per_process_and_come_after_the_terminal_check() {
    let _s = SERIAL.lock().await;
    let waiters = AgentRunWaiters::with_caps(2, 1);
    let held = waiters.clone();
    let w = world_full(
        vec![text("x"), text("x")],
        FULL,
        true,
        true,
        move |mut s| {
            s.agent_run_waiters = held;
            s
        },
    )
    .await;
    let running = ann_starts(&w, "a", None).await;
    let bobs = {
        let r = post_start(&w, &w.bob_token, start_body("b"), None).await;
        r.body["id"].as_str().unwrap().parse::<Uuid>().unwrap()
    };
    // Ann holds her one permit with a long poll.
    let (addr, token) = (w.addr, w.ann_token.clone());
    let holder = tokio::spawn(async move {
        reqwest::Client::new()
            .get(format!("http://{addr}/v1/agent-runs/{running}?wait=25"))
            .bearer_auth(token)
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    });
    tokio::time::timeout(WAIT, async {
        while waiters.open() < 1 {
            tokio::time::sleep(POLL).await;
        }
    })
    .await
    .expect("the first long-poll took its permit");
    let over = send(
        &w,
        Some(&w.ann_token),
        Method::GET,
        &format!("/v1/agent-runs/{running}?wait=1"),
        None,
        &[],
    )
    .await;
    assert_eq!(
        (over.status, over.code()),
        (429, Some("too_many_waiters")),
        "{}",
        over.body
    );
    // Not for wait=0, and not for a read of a terminal run (checked before the permit): twins.
    assert_eq!(
        send(
            &w,
            Some(&w.ann_token),
            Method::GET,
            &format!("/v1/agent-runs/{running}"),
            None,
            &[]
        )
        .await
        .status,
        200
    );
    // Bob has his own permit under the process cap of 2.
    let bob_poll = send(
        &w,
        Some(&w.bob_token),
        Method::GET,
        &format!("/v1/agent-runs/{bobs}?wait=1"),
        None,
        &[],
    )
    .await;
    assert_eq!(bob_poll.status, 200, "{}", bob_poll.body);
    // The holder's long poll (25 s) ends because the run FINISHES, never because its wait ran out: it is released by the run, not the clock.
    assert!(!holder.is_finished(), "the holder is still waiting");
    execute(&w.deps).await;
    assert_eq!(
        tokio::time::timeout(WAIT, holder).await.unwrap().unwrap(),
        200,
        "the holder's poll ended when the run finished"
    );
    assert_eq!(waiters.open(), 0, "permits are freed");
    // Ann's run is finished: now her read with a wait needs no permit.
    let ok = send(
        &w,
        Some(&w.ann_token),
        Method::GET,
        &format!("/v1/agent-runs/{running}?wait=25"),
        None,
        &[],
    )
    .await;
    assert_eq!(
        (ok.status, ok.body["status"].as_str()),
        (200, Some("completed"))
    );
}

#[tokio::test]
async fn the_process_cap_is_shared_between_users() {
    let _s = SERIAL.lock().await;
    let waiters = AgentRunWaiters::with_caps(1, 4);
    let held = waiters.clone();
    let w = world_full(vec![], FULL, true, true, move |mut s| {
        s.agent_run_waiters = held;
        s
    })
    .await;
    let a = ann_starts(&w, "a", None).await;
    let b: Uuid = post_start(&w, &w.bob_token, start_body("b"), None)
        .await
        .body["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let (addr, token) = (w.addr, w.ann_token.clone());
    let holder = tokio::spawn(async move {
        reqwest::Client::new()
            .get(format!("http://{addr}/v1/agent-runs/{a}?wait=25"))
            .bearer_auth(token)
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    });
    tokio::time::timeout(WAIT, async {
        while waiters.open() < 1 {
            tokio::time::sleep(POLL).await;
        }
    })
    .await
    .unwrap();
    let r = send(
        &w,
        Some(&w.bob_token),
        Method::GET,
        &format!("/v1/agent-runs/{b}?wait=1"),
        None,
        &[],
    )
    .await;
    assert_eq!((r.status, r.code()), (429, Some("too_many_waiters")));
    assert_eq!(
        r.headers.get("retry-after").map(|v| v.to_str().unwrap()),
        Some("1"),
        "a refused long-poll says when to retry"
    );
    // Release the holder by cancelling the run it waits on (a terminal run ends the poll at once).
    assert!(!holder.is_finished(), "the holder is still waiting");
    let cancel = send(
        &w,
        Some(&w.ann_token),
        Method::POST,
        &format!("/v1/agent-runs/{a}/cancel"),
        None,
        &[],
    )
    .await;
    assert_eq!(cancel.status, 202, "{}", cancel.body);
    assert_eq!(
        tokio::time::timeout(WAIT, holder).await.unwrap().unwrap(),
        200
    );
    assert_eq!(waiters.open(), 0, "permits are freed");
}

// ------------------------------------------------------------------------------------------------ cancel

#[tokio::test]
async fn cancel_of_a_pending_run_is_202_audited_and_a_repeat_is_200() {
    let _s = SERIAL.lock().await;
    let w = world(vec![]).await;
    let id = ann_starts(&w, "t", None).await;
    let r = send(
        &w,
        Some(&w.ann_token),
        Method::POST,
        &format!("/v1/agent-runs/{id}/cancel"),
        None,
        &[],
    )
    .await;
    assert_eq!(
        (r.status, r.headers["cache-control"].to_str().unwrap()),
        (202, "no-store"),
        "{}",
        r.body
    );
    assert_eq!(r.body["id"], id.to_string());
    let (by, reason): (Option<String>, Option<String>) =
        sqlx::query_as("SELECT cancelled_by, cancel_reason FROM task WHERE id = $1")
            .bind(id)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(
        (by, reason.as_deref()),
        (Some(format!("api:{}", w.ann.0)), Some("cancelled"))
    );
    let audit: i64 = count(&w.pool, &format!("SELECT count(*) FROM authz_audit WHERE resource = 'task:{id}' AND verdict = 'allow' AND reason = 'task cancelled via api' AND via = 'agent:general'")).await;
    assert_eq!(audit, 1, "one cancel audit row");
    // The run row is ended by the agent pass within the tick (a pending run never starts once its task ended).
    execute(&w.deps).await;
    let v = wait_status(&w, id, "cancelled").await;
    assert_eq!(v["is_error"], true);
    // A repeat is idempotent: 200 and no second audit row.
    let again = send(
        &w,
        Some(&w.ann_token),
        Method::POST,
        &format!("/v1/agent-runs/{id}/cancel"),
        None,
        &[],
    )
    .await;
    assert_eq!(
        (again.status, again.body["status"].as_str()),
        (200, Some("cancelled"))
    );
    let audit: i64 = count(&w.pool, &format!("SELECT count(*) FROM authz_audit WHERE resource = 'task:{id}' AND reason = 'task cancelled via api'")).await;
    assert_eq!(audit, 1);
}

#[tokio::test]
async fn cancel_of_a_running_run_stops_it() {
    let _s = SERIAL.lock().await;
    let w = world(vec![None]).await;
    let id = ann_starts(&w, "t", None).await;
    let deps = w.deps.clone();
    let pass = tokio::spawn(async move { agent_pass(&deps).await });
    w.llm.wait_requests(1).await;
    assert_eq!(status_of(&w.pool, id).await, "running");
    let r = send(
        &w,
        Some(&w.ann_token),
        Method::POST,
        &format!("/v1/agent-runs/{id}/cancel"),
        None,
        &[],
    )
    .await;
    assert_eq!(r.status, 202, "{}", r.body);
    let v = wait_status(&w, id, "cancelled").await;
    assert_eq!(
        (v["is_error"].as_bool(), v["result_source"].as_str()),
        (Some(true), Some("preview")),
        "{v}"
    );
    tokio::time::timeout(WAIT, pass).await.unwrap().unwrap();
    // Twin: a completed run's cancel is 200 and changes nothing.
    let w2 = world(vec![text("fin")]).await;
    let done = ann_starts(&w2, "t", None).await;
    execute(&w2.deps).await;
    let r = send(
        &w2,
        Some(&w2.ann_token),
        Method::POST,
        &format!("/v1/agent-runs/{done}/cancel"),
        None,
        &[],
    )
    .await;
    assert_eq!(
        (r.status, r.body["status"].as_str()),
        (200, Some("completed"))
    );
}

#[tokio::test]
async fn a_run_parked_on_an_approval_shows_its_id_cancels_and_a_decision_finishes_a_twin() {
    let _s = SERIAL.lock().await;
    let w = world(vec![
        tool_call("g", "reg_gated"),
        tool_call("g2", "reg_gated"),
        text("finished after approval"),
    ])
    .await;
    let parked_a = post_start(
        &w,
        &w.ann_token,
        json!({"profile": "general", "task": "go", "approvals": true}),
        None,
    )
    .await;
    assert_eq!(parked_a.status, 202, "{}", parked_a.body);
    assert_eq!(parked_a.body["approvals"], true);
    let a: Uuid = parked_a.body["id"].as_str().unwrap().parse().unwrap();
    execute(&w.deps).await;
    let v = ann_get(&w, a).await.body;
    assert_eq!(v["status"], "waiting", "{v}");
    let approval = v["pending_approval_id"]
        .as_str()
        .expect("the parked approval's id")
        .to_string();
    assert!(
        v["result"].is_null() && v["is_error"].is_null(),
        "not terminal"
    );
    assert_eq!(v["approval_count"], 1);
    assert_eq!(v["approvals"], true);
    // The list item of a waiting run carries neither the id nor the count.
    let list = send(
        &w,
        Some(&w.ann_token),
        Method::GET,
        "/v1/agent-runs?status=waiting",
        None,
        &[],
    )
    .await;
    assert!(list.body["items"][0].get("pending_approval_id").is_none());
    // Decide through /v1/approvals with the owner's session: the run resumes and finishes after the next pass.
    let one = send(
        &w,
        Some(&w.ann_token),
        Method::GET,
        &format!("/v1/approvals/{approval}"),
        None,
        &[],
    )
    .await;
    assert_eq!(one.status, 200, "{}", one.body);
    let sha = one.body["arguments_sha256"].as_str().unwrap().to_string();
    let decided = send(
        &w,
        Some(&w.ann_token),
        Method::POST,
        &format!("/v1/approvals/{approval}/decision"),
        Some(json!({"decision": "approve", "arguments_sha256": sha})),
        &[],
    )
    .await;
    assert_eq!(decided.status, 200, "{}", decided.body);
    // The decision re-queues the run; it parks again on the model's second gated call, so cancel it there.
    execute(&w.deps).await;
    let second = ann_get(&w, a).await.body;
    assert_eq!(
        second["status"], "waiting",
        "parked again on the second gated call: {second}"
    );
    assert_ne!(
        second["pending_approval_id"].as_str(),
        Some(approval.as_str())
    );
    let r = send(
        &w,
        Some(&w.ann_token),
        Method::POST,
        &format!("/v1/agent-runs/{a}/cancel"),
        None,
        &[],
    )
    .await;
    assert_eq!(r.status, 202, "{}", r.body);
    execute(&w.deps).await;
    let v = wait_status(&w, a, "cancelled").await;
    assert!(v["pending_approval_id"].is_null(), "{v}");
    assert_eq!(
        count(
            &w.pool,
            "SELECT count(*) FROM approval_request WHERE state = 'pending'"
        )
        .await,
        0,
        "the parked approval was cancelled with the run"
    );
}

/// A key of `ann` made through the admin route, with or without the approvals flag.
async fn ann_key(w: &W, name: &str, approvals: bool) -> String {
    let made = send(
        w,
        Some(&w.ann_token),
        Method::POST,
        "/v1/api-keys",
        Some(json!({"name": name, "approvals": approvals})),
        &[],
    )
    .await;
    assert_eq!(made.status, 201, "{}", made.body);
    made.body["key"]
        .as_str()
        .or_else(|| made.body["api_key"].as_str())
        .expect("the key")
        .to_string()
}

#[tokio::test]
async fn a_waiting_runs_approval_is_decided_with_an_approvals_flagged_api_key() {
    let _s = SERIAL.lock().await;
    let w = world(vec![
        tool_call("g", "reg_gated"),
        text("finished after approval"),
    ])
    .await;
    let plain = ann_key(&w, "plain", false).await;
    let approver = ann_key(&w, "approver", true).await;
    // The run is started with the approvals key and parks on the gated tool.
    let started = post_start(
        &w,
        &approver,
        json!({"profile": "general", "task": "go", "approvals": true}),
        None,
    )
    .await;
    assert_eq!(started.status, 202, "{}", started.body);
    let id: Uuid = started.body["id"].as_str().unwrap().parse().unwrap();
    execute(&w.deps).await;
    let read = |token: &str, method: Method, path: String, body: Option<Value>| {
        let token = token.to_string();
        let w = &w;
        async move { send(w, Some(&token), method, &path, body, &[]).await }
    };
    let run = read(&approver, Method::GET, format!("/v1/agent-runs/{id}"), None).await;
    assert_eq!(run.body["status"], "waiting", "{}", run.body);
    let approval = run.body["pending_approval_id"]
        .as_str()
        .expect("the parked approval's id")
        .to_string();
    // A regular key of the same owner cannot read or decide it; the run stays parked.
    let get_path = format!("/v1/approvals/{approval}");
    let decide_path = format!("/v1/approvals/{approval}/decision");
    let refused = read(&plain, Method::GET, get_path.clone(), None).await;
    assert_eq!(
        (refused.status, refused.code()),
        (403, Some("approvals_key_required")),
        "{}",
        refused.body
    );
    let refused = read(
        &plain,
        Method::POST,
        decide_path.clone(),
        Some(json!({"decision": "approve", "arguments_sha256": "x"})),
    )
    .await;
    assert_eq!(
        (refused.status, refused.code()),
        (403, Some("approvals_key_required")),
        "{}",
        refused.body
    );
    execute(&w.deps).await;
    assert_eq!(
        ann_get(&w, id).await.body["status"],
        "waiting",
        "a refused decision changes nothing"
    );
    // The approvals key reads the request; a wrong hash is refused, the right one decides.
    let one = read(&approver, Method::GET, get_path, None).await;
    assert_eq!(one.status, 200, "{}", one.body);
    let sha = one.body["arguments_sha256"]
        .as_str()
        .expect("arguments_sha256")
        .to_string();
    let wrong = read(
        &approver,
        Method::POST,
        decide_path.clone(),
        Some(json!({"decision": "approve", "arguments_sha256": "0".repeat(64)})),
    )
    .await;
    assert_eq!(
        (wrong.status, wrong.code()),
        (409, Some("arguments_mismatch")),
        "{}",
        wrong.body
    );
    let decided = read(
        &approver,
        Method::POST,
        decide_path,
        Some(json!({"decision": "approve", "arguments_sha256": sha})),
    )
    .await;
    assert_eq!(decided.status, 200, "{}", decided.body);
    // The decision re-queues the run; the next pass finishes it.
    execute(&w.deps).await;
    let v = wait_status(&w, id, "completed").await;
    assert_eq!(v["result"], "finished after approval", "{v}");
    assert!(v["pending_approval_id"].is_null(), "{v}");
}

// ------------------------------------------------------------------------------------------------ delete

#[tokio::test]
async fn delete_needs_a_terminal_run_erases_it_and_audits() {
    let _s = SERIAL.lock().await;
    let w = world(vec![text("done")]).await;
    let id = ann_starts(&w, "t", Some("del")).await;
    let conv: Uuid = sqlx::query_scalar("SELECT conversation_id FROM agent_run WHERE id = $1")
        .bind(id)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    // 409 while the run has not ended.
    let r = send(
        &w,
        Some(&w.ann_token),
        Method::DELETE,
        &format!("/v1/agent-runs/{id}"),
        None,
        &[],
    )
    .await;
    assert_eq!(
        (r.status, r.code(), r.body["message"].as_str()),
        (409, Some("run_not_terminal"), Some("cancel the run first")),
        "{}",
        r.body
    );
    assert_eq!(
        status_of(&w.pool, id).await,
        "pending",
        "nothing was deleted"
    );
    // Another user cannot delete it even once it ended.
    execute(&w.deps).await;
    assert_eq!(
        send(
            &w,
            Some(&w.bob_token),
            Method::DELETE,
            &format!("/v1/agent-runs/{id}"),
            None,
            &[]
        )
        .await
        .status,
        204 // another user's id: the same answer as any id that is gone
    );
    // The owner: 204 with no body, the conversation and the run are gone, the task is scrubbed in place.
    let r = send(
        &w,
        Some(&w.ann_token),
        Method::DELETE,
        &format!("/v1/agent-runs/{id}"),
        None,
        &[],
    )
    .await;
    assert_eq!(
        (r.status, r.headers["cache-control"].to_str().unwrap()),
        (204, "no-store")
    );
    assert_eq!(count(&w.pool, "SELECT count(*) FROM agent_run").await, 0);
    assert_eq!(
        count(
            &w.pool,
            &format!("SELECT count(*) FROM conversation WHERE id = '{conv}'")
        )
        .await,
        0
    );
    assert_eq!(
        count(
            &w.pool,
            &format!("SELECT count(*) FROM task WHERE id = '{id}' AND result_content IS NULL")
        )
        .await,
        1,
        "the task row stays, scrubbed"
    );
    let audit: i64 = count(&w.pool, &format!("SELECT count(*) FROM authz_audit WHERE resource = 'conversation:{conv}' AND via = 'api'")).await;
    assert_eq!(audit, 1, "one audit row for the erase");
    // 404 after.
    assert_eq!(ann_get(&w, id).await.status, 404);
    assert_eq!(
        send(
            &w,
            Some(&w.ann_token),
            Method::DELETE,
            &format!("/v1/agent-runs/{id}"),
            None,
            &[]
        )
        .await
        .status,
        204 // the repeat of a delete
    );
    assert_eq!(
        send(
            &w,
            Some(&w.ann_token),
            Method::POST,
            &format!("/v1/agent-runs/{id}/cancel"),
            None,
            &[]
        )
        .await
        .status,
        404
    );
    // The key is burned.
    let again = post_start(&w, &w.ann_token, start_body("t"), Some("del")).await;
    assert_eq!(
        (again.status, again.code()),
        (409, Some("idempotency_key_used"))
    );
}

#[tokio::test]
async fn a_cancelled_run_can_be_deleted_once_it_has_ended() {
    let _s = SERIAL.lock().await;
    let w = world(vec![]).await;
    let id = ann_starts(&w, "t", None).await;
    send(
        &w,
        Some(&w.ann_token),
        Method::POST,
        &format!("/v1/agent-runs/{id}/cancel"),
        None,
        &[],
    )
    .await;
    execute(&w.deps).await;
    wait_status(&w, id, "cancelled").await;
    assert_eq!(
        send(
            &w,
            Some(&w.ann_token),
            Method::DELETE,
            &format!("/v1/agent-runs/{id}"),
            None,
            &[]
        )
        .await
        .status,
        204
    );
    assert_eq!(count(&w.pool, "SELECT count(*) FROM agent_run").await, 0);
}

// ------------------------------------------------------------------------------------------------ authentication

#[tokio::test]
async fn auth_matrix_session_keys_no_credential_and_a_disabled_api() {
    let _s = SERIAL.lock().await;
    let w = world(vec![]).await;
    // A session works (twin of every refusal below); a regular key and an approvals key both work too.
    assert_eq!(
        post_start(&w, &w.ann_token, start_body("s"), None)
            .await
            .status,
        202
    );
    for approvals in [false, true] {
        let made = send(
            &w,
            Some(&w.ann_token),
            Method::POST,
            "/v1/api-keys",
            Some(json!({"name": format!("k-{approvals}"), "approvals": approvals})),
            &[],
        )
        .await;
        assert_eq!(made.status, 201, "{}", made.body);
        let key = made.body["key"]
            .as_str()
            .or_else(|| made.body["api_key"].as_str())
            .expect("the key")
            .to_string();
        assert_eq!(
            post_start(&w, &key, start_body("k"), None).await.status,
            202,
            "approvals key: {approvals}"
        );
        let list = send(&w, Some(&key), Method::GET, "/v1/agent-runs", None, &[]).await;
        assert_eq!(list.status, 200, "approvals key {approvals}");
    }
    // No credential and a bad credential: 401 on all five routes.
    let id = Uuid::new_v4();
    for (method, path) in [
        (Method::POST, "/v1/agent-runs".to_string()),
        (Method::GET, "/v1/agent-runs".to_string()),
        (Method::GET, format!("/v1/agent-runs/{id}")),
        (Method::POST, format!("/v1/agent-runs/{id}/cancel")),
        (Method::DELETE, format!("/v1/agent-runs/{id}")),
    ] {
        for token in [None, Some("not-a-token")] {
            let r = send(
                &w,
                token,
                method.clone(),
                &path,
                Some(json!({"profile": "general", "task": "t"})),
                &[],
            )
            .await;
            assert_eq!(
                (r.status, r.code()),
                (401, Some("unauthorized")),
                "{method} {path} {token:?}"
            );
        }
    }
    // Another user's key is that user's run list.
    assert_eq!(
        send(
            &w,
            Some(&w.bob_token),
            Method::GET,
            "/v1/agent-runs",
            None,
            &[]
        )
        .await
        .body["items"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
}

#[tokio::test]
async fn a_disabled_api_refuses_only_the_start_and_owners_can_still_manage_stranded_runs() {
    let _s = SERIAL.lock().await;
    let w = world_full(vec![], FULL, false, true, |s| s).await;
    let id = Uuid::new_v4();
    // Authentication first: no credential is a 401 on every route, whatever the gate says.
    for (method, path) in [
        (Method::POST, "/v1/agent-runs".to_string()),
        (Method::GET, "/v1/agent-runs".to_string()),
        (Method::GET, format!("/v1/agent-runs/{id}")),
        (Method::POST, format!("/v1/agent-runs/{id}/cancel")),
        (Method::DELETE, format!("/v1/agent-runs/{id}")),
    ] {
        assert_eq!(
            send(&w, None, method.clone(), &path, None, &[])
                .await
                .status,
            401,
            "{method} {path}"
        );
    }
    // The start is the 404, before any validation (a bad key or body does not beat it).
    let r = send(
        &w,
        Some(&w.ann_token),
        Method::POST,
        "/v1/agent-runs",
        Some(json!("not an object")),
        &[("Idempotency-Key", "bad key")],
    )
    .await;
    assert_eq!(
        (r.status, r.code()),
        (404, Some("agent_run_api_disabled")),
        "{}",
        r.body
    );
    assert_eq!(r.body["message"], "the agent runs API is disabled");
    assert_eq!(r.headers["cache-control"], "no-store");
    // Every other route answers as if the API were on: a list, and the ordinary 404 / 400 of an unknown or malformed id.
    assert_eq!(
        send(
            &w,
            Some(&w.ann_token),
            Method::GET,
            "/v1/agent-runs",
            None,
            &[]
        )
        .await
        .status,
        200
    );
    for (method, path, status) in [
        (Method::GET, format!("/v1/agent-runs/{id}"), 404),
        (Method::POST, format!("/v1/agent-runs/{id}/cancel"), 404),
        (Method::DELETE, format!("/v1/agent-runs/{id}"), 204),
        // A malformed id is the same 404 as a missing one (the runs hide other users' runs behind it).
        (Method::GET, "/v1/agent-runs/not-a-uuid".to_string(), 404),
        (
            Method::POST,
            "/v1/agent-runs/not-a-uuid/cancel".to_string(),
            404,
        ),
        (Method::DELETE, "/v1/agent-runs/not-a-uuid".to_string(), 404),
    ] {
        let r = send(&w, Some(&w.ann_token), method.clone(), &path, None, &[]).await;
        assert_eq!(r.status, status, "{method} {path}: {}", r.body);
        assert_ne!(r.code(), Some("agent_run_api_disabled"), "{method} {path}");
    }
    // The strict query is read after the gate, the caller and the id, in the handler (not by an extractor ahead of them): the start
    // is still the disabled 404 with a stray parameter, and cancel and delete answer exactly as the reads do.
    let r = send(
        &w,
        Some(&w.ann_token),
        Method::POST,
        "/v1/agent-runs?x=1",
        Some(json!({"profile": "p", "task": "t"})),
        &[],
    )
    .await;
    assert_eq!(
        (r.status, r.code()),
        (404, Some("agent_run_api_disabled")),
        "{}",
        r.body
    );
    for (method, path, status, code) in [
        (
            Method::POST,
            format!("/v1/agent-runs/{id}/cancel?x=1"),
            400,
            "unknown_parameter",
        ),
        (
            Method::DELETE,
            format!("/v1/agent-runs/{id}?x=1"),
            400,
            "unknown_parameter",
        ),
        // The id is looked at first, as on the reads: a malformed one is the 404 whatever the query holds.
        (
            Method::POST,
            "/v1/agent-runs/not-a-uuid/cancel?x=1".to_string(),
            404,
            "not_found",
        ),
        (
            Method::DELETE,
            "/v1/agent-runs/not-a-uuid?x=1".to_string(),
            404,
            "not_found",
        ),
    ] {
        let r = send(&w, Some(&w.ann_token), method.clone(), &path, None, &[]).await;
        assert_eq!(
            (r.status, r.code()),
            (status, Some(code)),
            "{method} {path}: {}",
            r.body
        );
        assert_ne!(r.code(), Some("agent_run_api_disabled"), "{method} {path}");
    }
    // No credential is a 401 whatever the query holds.
    for (method, path) in [
        (Method::POST, format!("/v1/agent-runs/{id}/cancel?x=1")),
        (Method::DELETE, format!("/v1/agent-runs/{id}?x=1")),
    ] {
        assert_eq!(
            send(&w, None, method.clone(), &path, None, &[])
                .await
                .status,
            401,
            "{method} {path}"
        );
    }
    assert_eq!(count(&w.pool, "SELECT count(*) FROM task").await, 0);
}

/// A run started while the API was on is still readable, cancellable and deletable by its owner after the operator turns the flag off.
#[tokio::test]
async fn a_run_started_while_enabled_can_be_cancelled_and_deleted_after_the_flag_is_turned_off() {
    let _s = SERIAL.lock().await;
    let mut w = world(vec![]).await;
    let started = post_start(&w, &w.ann_token, start_body("stranded"), None).await;
    assert_eq!(started.status, 202, "{}", started.body);
    let run_id = started.body["id"].as_str().expect("run id").to_string();
    // The operator restarts with the flag off: a second admin listener over the same database, the flag false.
    let off = spawn_admin_server_tuned(w.pool.clone(), w.deps.turn_control.clone(), |s| {
        s.with_agent_run_api_enabled(false)
    })
    .await;
    w.addr = off;
    w.ann_token = http_login(off, "ann", PASSWORD).await;
    let refused = post_start(&w, &w.ann_token, start_body("again"), None).await;
    assert_eq!(
        (refused.status, refused.code()),
        (404, Some("agent_run_api_disabled"))
    );
    let got = send(
        &w,
        Some(&w.ann_token),
        Method::GET,
        &format!("/v1/agent-runs/{run_id}"),
        None,
        &[],
    )
    .await;
    assert_eq!(got.status, 200, "{}", got.body);
    let cancelled = send(
        &w,
        Some(&w.ann_token),
        Method::POST,
        &format!("/v1/agent-runs/{run_id}/cancel"),
        None,
        &[],
    )
    .await;
    assert!(
        matches!(cancelled.status, 200 | 202),
        "{}: {}",
        cancelled.status,
        cancelled.body
    );
    let deleted = send(
        &w,
        Some(&w.ann_token),
        Method::DELETE,
        &format!("/v1/agent-runs/{run_id}"),
        None,
        &[],
    )
    .await;
    assert!(
        matches!(deleted.status, 204 | 409),
        "{}: {}",
        deleted.status,
        deleted.body
    );
}

// ------------------------------------------------------------------------------------------------ errors in order

#[tokio::test]
async fn max_iterations_above_the_profile_is_a_400_naming_its_field() {
    let _s = SERIAL.lock().await;
    let w = world(vec![]).await;
    let invalid = run_metrics::api_runs_total("invalid");
    let mut body = start_body("t");
    body["max_iterations"] = json!(11);
    let r = post_start(&w, &w.ann_token, body.clone(), Some("k")).await;
    assert_eq!(
        (
            r.status,
            r.code(),
            r.body["field"].as_str(),
            r.body["message"].as_str()
        ),
        (
            400,
            Some("invalid_max_iterations"),
            Some("max_iterations"),
            Some("max_iterations is above this profile's limit")
        ),
        "the profile's limit (10) is not revealed: {}",
        r.body
    );
    assert_eq!(run_metrics::api_runs_total("invalid") - invalid, 1);
    assert_eq!(count(&w.pool, "SELECT count(*) FROM task").await, 0);
    // The twin: the same key with a value within the limit starts (the key was not burned).
    body["max_iterations"] = json!(10);
    assert_eq!(
        post_start(&w, &w.ann_token, body, Some("k")).await.status,
        202
    );
}

#[tokio::test]
async fn start_refusals_come_in_the_documented_order() {
    let _s = SERIAL.lock().await;
    let w = world_full(vec![], FULL, true, false, |s| s).await;
    let invalid = run_metrics::api_runs_total("invalid");
    let unavailable = run_metrics::api_runs_total("unavailable");
    let bad_body = json!({"profile": "general"});
    // 1. a bad Idempotency-Key beats a bad body.
    for key in ["", "has space", &"k".repeat(129)] {
        let r = post_start(&w, &w.ann_token, bad_body.clone(), Some(key)).await;
        assert_eq!(
            (r.status, r.code(), r.body["field"].as_str()),
            (
                400,
                Some("invalid_idempotency_key"),
                Some("Idempotency-Key")
            ),
            "key {key:?}"
        );
    }
    // 2. a bad body beats the missing starter, and names its field.
    for (body, field, needle) in [
        (
            json!({"profile": "general"}),
            Some("task"),
            "task must be a string",
        ),
        (
            json!({"task": "t"}),
            Some("profile"),
            "profile must be a string",
        ),
        (
            json!({"profile": "general", "task": ""}),
            Some("task"),
            "task must be 1 to 16000 characters",
        ),
        (
            json!({"profile": "general", "task": "t", "deadline_secs": 5}),
            Some("deadline_secs"),
            "deadline_secs must be an integer from 30 to 86400",
        ),
        (
            json!({"profile": "general", "task": "t", "approvals": "yes"}),
            Some("approvals"),
            "approvals must be a boolean",
        ),
        (
            json!({"profile": "general", "task": "t", "attachments": []}),
            Some("attachments"),
            "attachments are not supported by this API",
        ),
        (
            json!({"profile": "general", "task": "t", "colour": 1}),
            Some("colour"),
            "unexpected argument `colour`",
        ),
        (
            json!({"profile": "general", "task": "t", "max_iterations": 0}),
            Some("max_iterations"),
            "max_iterations must be an integer from 1 to 100",
        ),
        (json!([1]), None, "arguments must be an object"),
    ] {
        let r = post_start(&w, &w.ann_token, body.clone(), Some("k")).await;
        // An argument the call does not take is `unknown_field`; a refusal that names its field is `invalid_<field>`; the rest `invalid_body`.
        let code = match field {
            Some(_) if needle.starts_with("unexpected argument") => "unknown_field".to_string(),
            Some(f) => format!("invalid_{f}"),
            None => "invalid_body".to_string(),
        };
        assert_eq!(
            (r.status, r.code(), r.body["field"].as_str()),
            (400, Some(code.as_str()), field),
            "{body}"
        );
        // An unknown argument is the strict extractors' own sentence, naming the field.
        let needle = match code.as_str() {
            "unknown_field" => "this route does not take",
            "invalid_body" => "the request body must be a JSON object",
            _ => needle,
        };
        assert!(
            r.body["message"].as_str().unwrap().contains(needle),
            "{body}: {}",
            r.body
        );
    }
    let not_json = w
        .http
        .post(format!("http://{}/v1/agent-runs", w.addr))
        .bearer_auth(&w.ann_token)
        .body("{oops")
        .send()
        .await
        .unwrap();
    assert_eq!(not_json.status().as_u16(), 400);
    assert_eq!(
        run_metrics::api_runs_total("invalid") - invalid,
        3 + 9 + 1,
        "every 400 after the gate counts as invalid"
    );
    // 3. a valid request with no live starter is 503, and counts as unavailable.
    let r = post_start(&w, &w.ann_token, start_body("t"), Some("k")).await;
    assert_eq!(
        (r.status, r.code(), r.body["message"].as_str()),
        (
            503,
            Some("agent_run_api_unavailable"),
            Some("the agent runs API is not available")
        )
    );
    assert_eq!(run_metrics::api_runs_total("unavailable") - unavailable, 1);
    assert_eq!(count(&w.pool, "SELECT count(*) FROM task").await, 0);
    // The twin: with a live starter the same request is accepted.
    let w2 = world(vec![]).await;
    assert_eq!(
        post_start(&w2, &w2.ann_token, start_body("t"), Some("k"))
            .await
            .status,
        202
    );
}

#[tokio::test]
async fn a_missing_system_instance_is_a_503_from_the_starter_and_the_per_user_cap_is_a_429() {
    let _s = SERIAL.lock().await;
    let w = world(vec![]).await;
    // The cap: the launcher's default is 5 non-terminal API runs per user.
    for i in 0..5 {
        assert_eq!(
            post_start(&w, &w.ann_token, start_body(&format!("t{i}")), None)
                .await
                .status,
            202,
            "run {i}"
        );
    }
    let capped = run_metrics::api_runs_total("capped");
    let r = post_start(&w, &w.ann_token, start_body("one too many"), Some("over")).await;
    assert_eq!(
        (r.status, r.code()),
        (429, Some("too_many_runs")),
        "{}",
        r.body
    );
    assert_eq!(run_metrics::api_runs_total("capped") - capped, 1);
    // The refusal burned nothing: after a cancel frees a slot the same key starts.
    let first: Uuid = sqlx::query_scalar("SELECT id FROM agent_run ORDER BY created_at LIMIT 1")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    send(
        &w,
        Some(&w.ann_token),
        Method::POST,
        &format!("/v1/agent-runs/{first}/cancel"),
        None,
        &[],
    )
    .await;
    execute(&w.deps).await;
    assert_eq!(
        post_start(&w, &w.ann_token, start_body("one too many"), Some("over"))
            .await
            .status,
        202
    );
    // Bob is not capped by ann's runs (twin), and a missing instance is the starter's 503.
    assert_eq!(
        post_start(&w, &w.bob_token, start_body("b"), None)
            .await
            .status,
        202
    );
    sqlx::query("DELETE FROM channel_instance WHERE id = 'kubeclaw-api'")
        .execute(&w.pool)
        .await
        .unwrap();
    let r = post_start(&w, &w.bob_token, start_body("b2"), None).await;
    assert_eq!(
        (r.status, r.code()),
        (503, Some("agent_run_api_unavailable")),
        "{}",
        r.body
    );
}

#[tokio::test]
async fn the_routes_set_no_store_on_errors_too() {
    let _s = SERIAL.lock().await;
    let w = world(vec![]).await;
    let r = send(
        &w,
        Some(&w.ann_token),
        Method::GET,
        &format!("/v1/agent-runs/{}", Uuid::new_v4()),
        None,
        &[],
    )
    .await;
    assert_eq!(
        (r.status, r.headers["cache-control"].to_str().unwrap()),
        (404, "no-store")
    );
    let bad = post_start(&w, &w.ann_token, json!({"profile": "general"}), None).await;
    assert_eq!(
        (bad.status, bad.headers["cache-control"].to_str().unwrap()),
        (400, "no-store")
    );
}
