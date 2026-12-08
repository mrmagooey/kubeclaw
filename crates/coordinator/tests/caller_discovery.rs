//! Caller discovery (API programme cycle F, F-02): `GET /v1/tools` and `GET /v1/agent-profiles` on a real admin listener with the real
//! launcher. The two consistency properties are the point: over every tool and every profile of the world, "listed" is exactly "a
//! start does not answer `tool_not_available` / `agent_not_available`", for the credentials the lists accept.
//!
//! The world: ann holds every grant, bob only `tool:plain`, cat nothing, dan everything but `api:tool_calls`. The API channel's
//! ceiling lacks `tool:outside` and `agent:`-profiles other than the three it names. No model is scripted: nothing here reaches one.

#![allow(dead_code)]

mod common;

use async_trait::async_trait;
use common::approvals_world::{seed_password, PASSWORD};
use common::{
    http_login, insert_tool, insert_user, rich_deps, spawn_admin_server_tuned, RecordingSink,
};
use kubeclaw_coordinator::admin::AdminState;
use kubeclaw_coordinator::jobs::FakeJobRunner;
use kubeclaw_coordinator::llm::{CompletionRequest, CompletionStream, LlmProvider};
use kubeclaw_coordinator::turn::agent::api::ApiRunStarter;
use kubeclaw_coordinator::turn::agent::launcher::TurnAgentLauncher;
use kubeclaw_coordinator::turn::control::TurnControl;
use kubeclaw_coordinator::FakeCapability;
use kubeclaw_store::agent_profile::{self, AgentMode, AgentProfile};
use kubeclaw_store::api_key::{self, CreateOutcome};
use kubeclaw_store::registry::{ensure_api_channel, API_CHANNEL_INSTANCE};
use kubeclaw_store::PrincipalId;
use reqwest::Method;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

const IMAGE_MARKER: &str = "marker-image-leak";
const EXEC_MARKER: &str = "marker-exec-leak";
const CRED_MARKER: &str = "marker-cred-leak";
const PROMPT_MARKER: &str = "MARKER-PROMPT-LEAK";

struct NoModel;

#[async_trait]
impl LlmProvider for NoModel {
    async fn complete(&self, _req: CompletionRequest) -> anyhow::Result<CompletionStream> {
        Err(anyhow::anyhow!("no model request is expected"))
    }
    fn supports_images(&self) -> bool {
        true
    }
}

struct W {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    _launcher: Arc<TurnAgentLauncher>,
    /// The capability the registry holds: a listing must never dial it.
    cap: Arc<FakeCapability>,
    addr: std::net::SocketAddr,
    http: reqwest::Client,
    ann: PrincipalId,
    tokens: HashMap<&'static str, String>,
}

struct Resp {
    status: u16,
    body: Value,
}

impl Resp {
    fn code(&self) -> Option<&str> {
        self.body["code"].as_str()
    }
    fn names(&self) -> Vec<String> {
        self.body["items"]
            .as_array()
            .unwrap_or(&vec![])
            .iter()
            .map(|i| i["name"].as_str().unwrap().to_string())
            .collect()
    }
}

async fn role(pool: &PgPool, name: &str, resources: &[&str]) {
    let id = Uuid::new_v4();
    sqlx::query("INSERT INTO role (id, name) VALUES ($1, $2)")
        .bind(id)
        .bind(name)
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
}

async fn bind(pool: &PgPool, role: &str, kind: &str, subject: &str) {
    sqlx::query("INSERT INTO role_binding (role_id, subject_kind, subject_id) SELECT id, $2, $3 FROM role WHERE name = $1")
        .bind(role)
        .bind(kind)
        .bind(subject)
        .execute(pool)
        .await
        .unwrap();
}

async fn profile(pool: &PgPool, name: &str, tools: &[&str], modes: AgentMode) {
    agent_profile::put(
        pool,
        &AgentProfile {
            name: name.to_string(),
            description: format!("the {name} profile"),
            system_prompt: PROMPT_MARKER.to_string(),
            model: None,
            tools: tools.iter().map(|t| t.to_string()).collect(),
            max_iterations: 10,
            max_output_tokens: None,
            timeout_seconds: 300,
            default_deadline_seconds: 1234,
            thinking_budget_tokens: None,
            modes,
            updated_at: chrono::Utc::now(),
        },
    )
    .await
    .unwrap();
}

const PLAIN_SCHEMA: &str =
    r#"{"type":"object","properties":{"x":{"type":"string"}},"required":["x"]}"#;

async fn registry(pool: &PgPool) {
    for t in ["plain", "gated", "bg", "outside", "other", "leaky"] {
        insert_tool(pool, t).await;
    }
    sqlx::query("UPDATE tool_manifest SET requires_approval = true WHERE name = 'gated'")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("UPDATE tool_manifest SET background_deadline_seconds = 60 WHERE name = 'bg'")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("UPDATE tool_manifest SET args_json_schema = $1::jsonb WHERE name = 'plain'")
        .bind(PLAIN_SCHEMA)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("UPDATE tool_manifest SET image = $1, exec = $2::jsonb, credentials = ARRAY[$3] WHERE name = 'leaky'")
        .bind(format!("registry.example/{IMAGE_MARKER}@sha256:{}", "0".repeat(64)))
        .bind(json!({"argv": [format!("/bin/{EXEC_MARKER}")]}).to_string())
        .bind(CRED_MARKER)
        .execute(pool)
        .await
        .unwrap();
}

async fn key(
    pool: &PgPool,
    user: PrincipalId,
    name: &str,
    approvals: bool,
    scope: Option<&[&str]>,
) -> String {
    let outcome = match scope {
        Some(s) => {
            api_key::create_scoped(
                pool,
                user.0,
                name,
                None,
                &s.iter().map(|t| t.to_string()).collect::<Vec<_>>(),
            )
            .await
        }
        None => api_key::create_with_approvals(pool, user.0, name, None, approvals).await,
    };
    match outcome.unwrap() {
        CreateOutcome::Created { plaintext, .. } => plaintext,
        CreateOutcome::NameTaken => panic!("key name taken"),
    }
}

/// An engine that decides like the real one but does not audit: what a `DryRun` passed to a start would be.
struct NonAuditing(kubeclaw_policy::SqlPolicyEngine);

#[async_trait]
impl kubeclaw_policy::PolicyEngine for NonAuditing {
    async fn authorize(
        &self,
        req: &kubeclaw_policy::AuthzRequest,
    ) -> anyhow::Result<kubeclaw_policy::Decision> {
        self.0.authorize(req).await
    }
    async fn effective_grants(
        &self,
        principal: PrincipalId,
    ) -> anyhow::Result<kubeclaw_policy::PermissionSet> {
        self.0.effective_grants(principal).await
    }
    async fn evaluate(
        &self,
        req: &kubeclaw_policy::AuthzRequest,
    ) -> anyhow::Result<kubeclaw_policy::Evaluation> {
        self.0.evaluate(req).await
    }
    async fn decision_context(
        &self,
        principal: PrincipalId,
        channel: Option<&kubeclaw_store::ChannelInstanceId>,
    ) -> anyhow::Result<kubeclaw_policy::DecisionContext> {
        self.0.decision_context(principal, channel).await
    }
    fn audits(&self) -> bool {
        false
    }
}

async fn world_with(enabled: bool, starter: bool) -> W {
    world_full(enabled, starter, false).await
}

async fn world_full(enabled: bool, starter: bool, non_auditing: bool) -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    ensure_api_channel(&pool).await.unwrap();
    let mut ids = HashMap::new();
    for u in ["ann", "bob", "cat", "dan"] {
        let id = insert_user(&pool, u).await;
        seed_password(&pool, id).await;
        ids.insert(u, id);
    }
    registry(&pool).await;
    sqlx::query("INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks) VALUES ('toolcap', $1, 'http://toolcap.test/mcp', '{}', '{}')")
        .bind(format!("registry.example/toolcap@sha256:{}", "0".repeat(64)))
        .execute(&pool)
        .await
        .unwrap();
    profile(
        &pool,
        "general",
        &["plain", "gated", "bg", "outside", "other"],
        AgentMode::Both,
    )
    .await;
    profile(&pool, "bgonly", &["*"], AgentMode::Background).await;
    profile(&pool, "fgonly", &["plain"], AgentMode::Foreground).await;
    profile(&pool, "ungranted", &["plain"], AgentMode::Both).await;
    profile(&pool, "overceiling", &["plain"], AgentMode::Both).await;
    let api = ["api:agent_runs", "api:tool_calls"];
    let ann_all: Vec<&str> = api
        .iter()
        .copied()
        .chain([
            "agent:general",
            "agent:bgonly",
            "agent:fgonly",
            "agent:overceiling",
            "tool:plain",
            "tool:gated",
            "tool:bg",
            "tool:outside",
            "tool:leaky",
            "capability:toolcap",
        ])
        .collect();
    role(&pool, "ann-all", &ann_all).await;
    bind(&pool, "ann-all", "user", &ids["ann"].0.to_string()).await;
    role(
        &pool,
        "bob-plain",
        &[
            "tool:plain",
            "api:tool_calls",
            "api:agent_runs",
            "agent:general",
        ],
    )
    .await;
    bind(&pool, "bob-plain", "user", &ids["bob"].0.to_string()).await;
    role(
        &pool,
        "dan-noapi",
        &["api:agent_runs", "agent:general", "tool:plain"],
    )
    .await;
    bind(&pool, "dan-noapi", "user", &ids["dan"].0.to_string()).await;
    // The API channel's ceiling: no tool:outside, no agent:overceiling.
    let ceiling: Vec<&str> = api
        .iter()
        .copied()
        .chain([
            "agent:general",
            "agent:bgonly",
            "agent:fgonly",
            "agent:ungranted",
            "tool:plain",
            "tool:gated",
            "tool:bg",
            "tool:leaky",
            "capability:toolcap",
        ])
        .collect();
    role(&pool, "api-ceiling", &ceiling).await;
    bind(
        &pool,
        "api-ceiling",
        "channel_instance",
        API_CHANNEL_INSTANCE,
    )
    .await;
    sqlx::query("UPDATE channel_instance SET ceiling_role = 'api-ceiling' WHERE id = $1")
        .bind(API_CHANNEL_INSTANCE)
        .execute(&pool)
        .await
        .unwrap();

    let cap = Arc::new(FakeCapability::new(
        vec![kubeclaw_coordinator::capability::McpTool {
            name: "echo".into(),
            description: "echo".into(),
            input_schema: json!({"type": "object"}),
            title: None,
            output_schema: None,
            annotations: None,
        }],
        HashMap::new(),
    ));
    let mut deps = rich_deps(
        pool.clone(),
        kubeclaw_coordinator::llm::direct::DirectCallProvider::wrap(Arc::new(NoModel)),
        cap.clone(),
        Arc::new(RecordingSink::default()),
    );
    deps.jobs = Arc::new(FakeJobRunner::new(HashMap::new()));
    if non_auditing {
        deps.policy = Arc::new(NonAuditing(kubeclaw_policy::SqlPolicyEngine::new(
            pool.clone(),
        )));
    }
    deps.turn_control = Arc::new(TurnControl::new(Duration::from_secs(60)));
    let turn_control = deps.turn_control.clone();
    let launcher = Arc::new(TurnAgentLauncher::new(Arc::new(deps)));
    let weak = Arc::downgrade(&(launcher.clone() as Arc<dyn ApiRunStarter>));
    let addr = spawn_admin_server_tuned(pool.clone(), turn_control, move |s: AdminState| {
        let s = s.with_agent_run_api_enabled(enabled);
        if starter {
            s.with_agent_run_api(weak)
        } else {
            s
        }
    })
    .await;
    let mut tokens = HashMap::new();
    for u in ["ann", "bob", "cat", "dan"] {
        tokens.insert(u, http_login(addr, u, PASSWORD).await);
    }
    let ann = ids["ann"];
    tokens.insert("ann-key", key(&pool, ann, "plain", false, None).await);
    tokens.insert(
        "ann-approvals",
        key(&pool, ann, "approvals", true, None).await,
    );
    tokens.insert(
        "ann-scoped",
        key(
            &pool,
            ann,
            "scoped",
            false,
            Some(&["plain", "outside", "other"]),
        )
        .await,
    );
    tokens.insert(
        "ann-scoped-gated",
        key(&pool, ann, "scoped-gated", false, Some(&["gated"])).await,
    );
    W {
        pool,
        _g: g,
        _launcher: launcher,
        cap,
        addr,
        http: reqwest::Client::new(),
        ann,
        tokens,
    }
}

async fn world() -> W {
    world_with(true, true).await
}

async fn send(w: &W, token: Option<&str>, method: Method, path: &str, body: Option<Value>) -> Resp {
    let mut req = w.http.request(method, format!("http://{}{path}", w.addr));
    if let Some(t) = token {
        req = req.bearer_auth(t);
    }
    if let Some(b) = body {
        req = req.json(&b);
    }
    let r = req.send().await.unwrap();
    let status = r.status().as_u16();
    let bytes = r.bytes().await.unwrap();
    Resp {
        status,
        body: serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    }
}

async fn get(w: &W, who: &str, path: &str) -> Resp {
    send(w, Some(&w.tokens[who].clone()), Method::GET, path, None).await
}

async fn audit_rows(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM authz_audit")
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Starts a call or a run and, when it was accepted, ends it again at once (the per-user caps of live API runs and running tasks are
/// small, and nothing here executes a run).
async fn start(w: &W, who: &str, path: &str, body: Value) -> Resp {
    let r = send(
        w,
        Some(&w.tokens[who].clone()),
        Method::POST,
        path,
        Some(body),
    )
    .await;
    if r.status == 202 {
        sqlx::query("DELETE FROM agent_run WHERE status IN ('pending', 'running', 'waiting')")
            .execute(&w.pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM task WHERE source = 'agent' AND status = 'running'")
            .execute(&w.pool)
            .await
            .unwrap();
    }
    r
}

const REGISTRY: [&str; 6] = ["plain", "gated", "bg", "outside", "other", "leaky"];

// ------------------------------------------------------------------------------------------------ tools

#[tokio::test]
async fn tools_are_what_the_users_grants_the_api_ceiling_and_the_registry_allow() {
    let w = world().await;
    let r = get(&w, "ann", "/v1/tools").await;
    assert_eq!(r.status, 200, "{}", r.body);
    // Granted and under the ceiling and foreground: plain, gated (needs approvals), leaky. Not: bg (background), outside (ceiling),
    // other (not granted).
    assert_eq!(r.names(), ["gated", "leaky", "plain"], "{}", r.body);
    assert!(r.body["next_cursor"].is_null());
    let item = |n: &str| {
        r.body["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["name"] == n)
            .unwrap()
            .clone()
    };
    assert_eq!(item("gated")["requires_approval"], true);
    assert_eq!(item("plain")["requires_approval"], false);
    // The schema is the registered one, the description the tool's.
    let schema: Value = serde_json::from_str(PLAIN_SCHEMA).unwrap();
    assert_eq!(item("plain")["args_json_schema"], schema);
    assert_eq!(item("plain")["description"], "test tool plain");
    // Item keys are exactly these four.
    let keys: BTreeSet<_> = item("plain").as_object().unwrap().keys().cloned().collect();
    assert_eq!(
        keys,
        [
            "args_json_schema",
            "description",
            "name",
            "requires_approval"
        ]
        .iter()
        .map(|s| s.to_string())
        .collect()
    );
    // A reading writes nothing: no audit row, no run.
    let before = audit_rows(&w.pool).await;
    for _ in 0..3 {
        assert_eq!(get(&w, "ann", "/v1/tools").await.status, 200);
    }
    assert_eq!(
        audit_rows(&w.pool).await,
        before,
        "the listing is not audited"
    );
    let runs: i64 = sqlx::query_scalar("SELECT count(*) FROM agent_run")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(runs, 0);
}

#[tokio::test]
async fn every_credential_kind_is_served_and_a_scope_only_narrows() {
    let w = world().await;
    for who in ["ann", "ann-key", "ann-approvals"] {
        assert_eq!(
            get(&w, who, "/v1/tools").await.names(),
            ["gated", "leaky", "plain"],
            "{who}"
        );
        assert_eq!(
            get(&w, who, "/v1/agent-profiles").await.status,
            200,
            "{who}"
        );
    }
    // The scoped key names plain, outside and other: only plain survives the user's grants and the ceiling.
    let r = get(&w, "ann-scoped", "/v1/tools").await;
    assert_eq!(
        (r.status, r.names()),
        (200, vec!["plain".to_string()]),
        "{}",
        r.body
    );
    // Twin: a scope naming only a tool the user may call.
    assert_eq!(
        get(&w, "ann-scoped-gated", "/v1/tools").await.names(),
        ["gated"]
    );
    // A scoped key cannot read profiles.
    let r = get(&w, "ann-scoped", "/v1/agent-profiles").await;
    assert_eq!((r.status, r.code()), (403, Some("key_scope")));
    // ...nor anything else outside its routes (the confinement list gained exactly GET /v1/tools).
    for path in [
        "/v1/audit",
        "/v1/api-keys",
        "/v1/approvals",
        "/v1/usage",
        "/v1/access-grants",
        "/v1/agent-runs",
    ] {
        let r = get(&w, "ann-scoped", path).await;
        assert_eq!((r.status, r.code()), (403, Some("key_scope")), "{path}");
    }
    let r = send(
        &w,
        Some(&w.tokens["ann-scoped"].clone()),
        Method::POST,
        "/v1/tools",
        Some(json!({})),
    )
    .await;
    assert_eq!(r.status, 405);
}

#[tokio::test]
async fn a_user_with_no_grants_sees_empty_pages_and_one_without_the_api_permission_sees_no_tools() {
    let w = world().await;
    for path in ["/v1/tools", "/v1/agent-profiles"] {
        let r = get(&w, "cat", path).await;
        assert_eq!(
            (
                r.status,
                r.body["items"].clone(),
                r.body["next_cursor"].clone()
            ),
            (200, json!([]), Value::Null),
            "{path}"
        );
    }
    // bob holds tool:plain only.
    assert_eq!(get(&w, "bob", "/v1/tools").await.names(), ["plain"]);
    // dan may start runs but not direct calls: no tools listed, and a start says api_not_permitted (not tool_not_available).
    assert_eq!(
        get(&w, "dan", "/v1/tools").await.names(),
        Vec::<String>::new()
    );
    let r = start(&w, "dan", "/v1/tool-calls", json!({"tool": "plain"})).await;
    assert_eq!((r.status, r.code()), (403, Some("api_not_permitted")));
    assert_eq!(
        get(&w, "dan", "/v1/agent-profiles").await.names(),
        ["general"]
    );
}

#[tokio::test]
async fn the_name_filter_pages_and_strictness() {
    let w = world().await;
    assert_eq!(
        get(&w, "ann", "/v1/tools?name=plain").await.names(),
        ["plain"]
    );
    assert_eq!(
        get(&w, "ann", "/v1/tools?name=outside").await.names(),
        Vec::<String>::new()
    );
    // Paging: limit 1 walks every row.
    let (mut seen, mut cursor) = (Vec::new(), None::<String>);
    loop {
        let q = match &cursor {
            Some(c) => format!("/v1/tools?limit=1&cursor={c}"),
            None => "/v1/tools?limit=1".to_string(),
        };
        let r = get(&w, "ann", &q).await;
        assert_eq!(r.status, 200, "{}", r.body);
        seen.extend(r.names());
        cursor = r.body["next_cursor"].as_str().map(str::to_string);
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(seen, ["gated", "leaky", "plain"]);
    for (path, code) in [
        ("/v1/tools?bogus=1", "unknown_parameter"),
        ("/v1/tools?limit=0", "invalid_limit"),
        ("/v1/agent-profiles?name=x", "unknown_parameter"),
        ("/v1/tools?cursor=zz", "invalid_cursor"),
    ] {
        let r = get(&w, "ann", path).await;
        assert_eq!((r.status, r.code()), (400, Some(code)), "{path}");
    }
    let r = send(&w, None, Method::GET, "/v1/tools", None).await;
    assert_eq!(r.status, 401);
}

#[tokio::test]
async fn disabled_and_unwired_answer_what_a_start_answers() {
    let w = world_with(false, true).await;
    for path in ["/v1/tools", "/v1/agent-profiles"] {
        let r = get(&w, "ann", path).await;
        assert_eq!(
            (r.status, r.code()),
            (404, Some("agent_run_api_disabled")),
            "{path}"
        );
    }
    let start = send(
        &w,
        Some(&w.tokens["ann"].clone()),
        Method::POST,
        "/v1/tool-calls",
        Some(json!({"tool": "plain"})),
    )
    .await;
    assert_eq!(
        (start.status, start.code()),
        (404, Some("agent_run_api_disabled"))
    );
    let w = world_with(true, false).await;
    for path in ["/v1/tools", "/v1/agent-profiles"] {
        let r = get(&w, "ann", path).await;
        assert_eq!(
            (r.status, r.code()),
            (503, Some("agent_run_api_unavailable")),
            "{path}"
        );
    }
}

// ------------------------------------------------------------------------------------------------ the consistency properties

#[tokio::test]
async fn a_tool_is_listed_if_and_only_if_a_start_does_not_refuse_it_as_unavailable() {
    let w = world().await;
    let mut tested = 0;
    // Every credential kind: a login session, a plain key, an approvals key, a scoped key (outside and inside the gated tool) and a
    // second user. `approvals: true` is accepted from every one of them for a gated tool (the call parks until its owner decides), so
    // `requires_approval` is the same statement for each.
    for who in [
        "ann",
        "ann-key",
        "ann-approvals",
        "ann-scoped",
        "ann-scoped-gated",
        "bob",
    ] {
        let listed = get(&w, who, "/v1/tools").await;
        assert_eq!(listed.status, 200);
        let by_name: HashMap<String, bool> = listed.body["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| {
                (
                    i["name"].as_str().unwrap().to_string(),
                    i["requires_approval"].as_bool().unwrap(),
                )
            })
            .collect();
        for tool in REGISTRY {
            for approvals in [false, true] {
                let r = start(
                    &w,
                    who,
                    "/v1/tool-calls",
                    json!({"tool": tool, "approvals": approvals}),
                )
                .await;
                // A scoped key names its scope: outside it a start is key_scope, which is listing-consistent (not listed).
                let refused = r.status == 403
                    && matches!(r.code(), Some("tool_not_available") | Some("key_scope"));
                let startable = by_name.get(tool).is_some_and(|gated| approvals || !gated);
                assert_eq!(
                    !refused, startable,
                    "{who} {tool} approvals={approvals}: {} {}",
                    r.status, r.body
                );
                if !refused {
                    assert_eq!(r.status, 202, "{who} {tool}: {}", r.body);
                }
                tested += 1;
            }
        }
    }
    assert_eq!(tested, 72);
}

#[tokio::test]
async fn a_profile_is_listed_if_and_only_if_a_start_does_not_refuse_it_as_unavailable() {
    let w = world().await;
    let names = [
        "general",
        "bgonly",
        "fgonly",
        "ungranted",
        "overceiling",
        "kubeclaw-tool-call",
        "missing",
    ];
    for who in ["ann", "ann-key", "ann-approvals", "bob", "dan", "cat"] {
        let listed = get(&w, who, "/v1/agent-profiles").await;
        assert_eq!(listed.status, 200, "{}", listed.body);
        let listed: BTreeSet<String> = listed.names().into_iter().collect();
        assert!(!listed.contains("kubeclaw-tool-call"));
        for name in names {
            let r = start(
                &w,
                who,
                "/v1/agent-runs",
                json!({"profile": name, "task": "t"}),
            )
            .await;
            let startable = r.status == 202;
            assert_eq!(
                listed.contains(name),
                startable,
                "{who} {name}: {} {}",
                r.status,
                r.body
            );
            if !startable {
                assert!(
                    matches!(
                        r.code(),
                        Some("agent_not_available") | Some("api_not_permitted")
                    ),
                    "{who} {name}: {}",
                    r.body
                );
            }
        }
    }
    // The expected set for ann: general and bgonly pass; fgonly is foreground only; ungranted is not held; overceiling is outside the ceiling.
    assert_eq!(
        get(&w, "ann", "/v1/agent-profiles").await.names(),
        ["bgonly", "general"]
    );
}

#[tokio::test]
async fn a_profile_shows_the_tools_a_run_would_be_offered_and_nothing_operator_side() {
    let w = world().await;
    let r = get(&w, "ann", "/v1/agent-profiles").await;
    let general = r.body["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["name"] == "general")
        .unwrap()
        .clone();
    // general lists plain, gated, bg, outside, other: a run without approvals is offered plain only (gated needs approvals, bg is a
    // background tool, outside is over the ceiling, other is not granted).
    assert_eq!(general["tools"], json!(["plain"]));
    assert_eq!(general["default_deadline_secs"], 1234);
    assert_eq!(general["description"], "the general profile");
    let keys: BTreeSet<_> = general.as_object().unwrap().keys().cloned().collect();
    assert_eq!(
        keys,
        ["default_deadline_secs", "description", "name", "tools"]
            .iter()
            .map(|s| s.to_string())
            .collect()
    );
    // bob's run is offered what bob holds: plain.
    let r = get(&w, "bob", "/v1/agent-profiles").await;
    assert_eq!(r.body["items"][0]["tools"], json!(["plain"]));
}

#[tokio::test]
async fn a_listing_never_dials_a_capability_and_mints_no_token() {
    let w = world().await;
    for who in ["ann", "ann-key", "ann-approvals", "bob"] {
        assert_eq!(get(&w, who, "/v1/agent-profiles").await.status, 200);
        assert_eq!(get(&w, who, "/v1/tools").await.status, 200);
    }
    assert!(
        w.cap.calls().is_empty(),
        "a listing dialled a capability: {:?}",
        w.cap.calls()
    );
    // The profile's tools are registry tools: the capability's own tool is not enumerated (a run still offers it to the model).
    let r = get(&w, "ann", "/v1/agent-profiles").await;
    for item in r.body["items"].as_array().unwrap() {
        for t in item["tools"].as_array().unwrap() {
            assert!(!t.as_str().unwrap().starts_with("toolcap__"), "{item}");
        }
    }
}

#[tokio::test]
async fn name_and_scope_narrow_before_any_decision_and_the_listing_writes_no_audit_row() {
    let w = world().await;
    let before = audit_rows(&w.pool).await;
    assert_eq!(
        get(&w, "ann", "/v1/tools?name=plain").await.names(),
        ["plain"]
    );
    assert!(get(&w, "ann", "/v1/tools?name=nosuch")
        .await
        .names()
        .is_empty());
    assert_eq!(
        get(&w, "ann-scoped-gated", "/v1/tools").await.names(),
        ["gated"]
    );
    assert_eq!(audit_rows(&w.pool).await, before);
}

/// A non-auditing engine in the place of the real one never starts anything: both starts are an internal error and write no run.
#[tokio::test]
async fn a_non_auditing_engine_cannot_gate_a_start() {
    let w = world_full(true, true, true).await;
    for (path, body) in [
        ("/v1/tool-calls", json!({"tool": "plain"})),
        ("/v1/agent-runs", json!({"profile": "general", "task": "t"})),
    ] {
        let r = start(&w, "ann", path, body).await;
        assert_eq!(
            (r.status, r.code()),
            (500, Some("internal_error")),
            "{path}: {}",
            r.body
        );
    }
    let runs: i64 = sqlx::query_scalar("SELECT count(*) FROM agent_run")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(runs, 0);
    // Listing is a dry run and still answers.
    assert_eq!(
        get(&w, "ann", "/v1/tools").await.names(),
        ["gated", "leaky", "plain"]
    );
}

#[tokio::test]
async fn nothing_operator_side_leaks_into_either_list() {
    let w = world().await;
    for who in ["ann", "ann-key"] {
        for path in ["/v1/tools", "/v1/agent-profiles"] {
            let text = get(&w, who, path).await.body.to_string();
            for marker in [
                IMAGE_MARKER,
                EXEC_MARKER,
                CRED_MARKER,
                PROMPT_MARKER,
                "sha256",
                "registry.example",
                "timeout",
                "resources",
                "argv",
            ] {
                assert!(!text.contains(marker), "{path} shows {marker}: {text}");
            }
        }
    }
    // The leaky tool itself is listed: the markers are in its manifest, not in its listing.
    assert!(get(&w, "ann", "/v1/tools?name=leaky")
        .await
        .names()
        .contains(&"leaky".to_string()));
}
