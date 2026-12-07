//! Convention 12 (docs/specs/2026-12-06-v2-api-consistency.md): the OpenAPI declarations are complete and honest.
//!
//! - Completeness: EVERY route of `route_table()` is declared (there is no list of exceptions), and a declaration has a success
//!   response, a request body where the route reads one, and query parameters that the route accepts.
//! - The traffic half of the convention is `admin::openapi::check`, a layer inside `admin::router` (tests and `test-hooks` only): every
//!   request and response of every test in this crate is validated against its declaration, and a violation fails the test binary.

use std::collections::BTreeSet;
use std::sync::Arc;

use kubeclaw_broker::{Catalog, KeyRing};
use kubeclaw_coordinator::admin::openapi::{self, Resp};
use kubeclaw_coordinator::admin::route_table;
use kubeclaw_coordinator::auth::Authenticator;
use kubeclaw_coordinator::{admin_router, AdminState, ConnectionRegistry, LocalAuthenticator};
use kubeclaw_policy::{PolicyEngine, SqlPolicyEngine};
use reqwest::Method;
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

fn table() -> BTreeSet<(String, String)> {
    route_table()
        .into_iter()
        .map(|s| (s.method.to_string(), s.path.to_string()))
        .collect()
}

#[test]
fn every_route_of_the_table_is_declared() {
    let undeclared = openapi::undeclared();
    assert!(
        undeclared.is_empty(),
        "routes with no declaration (declare them in their module's `api()` and add it to `openapi/declared.rs`): {undeclared:?}"
    );
    let declared: BTreeSet<(String, String)> = openapi::declared()
        .iter()
        .filter(|d| !d.probe)
        .map(|d| (d.method.to_string(), d.path.to_string()))
        .collect();
    assert_eq!(
        declared,
        table(),
        "the declarations and the route table differ"
    );
}

#[test]
fn declarations_match_the_table_and_are_well_formed() {
    let table = table();
    let mut seen = BTreeSet::new();
    for d in openapi::declared() {
        let key = (d.method.to_string(), d.path.to_string());
        assert!(
            seen.insert(key.clone()),
            "{} {} is declared twice",
            d.method,
            d.path
        );
        assert!(
            d.probe || table.contains(&key),
            "{} {} is declared but is not in route_table()",
            d.method,
            d.path
        );
        assert!(
            !d.summary.is_empty() && !d.tag.is_empty(),
            "{} {} needs a summary and a tag",
            d.method,
            d.path
        );
        assert!(
            !d.responses.is_empty(),
            "{} {} declares no success response",
            d.method,
            d.path
        );
        assert!(
            d.responses.iter().all(|(s, _)| (200..400).contains(s)),
            "{} {}: success statuses only",
            d.method,
            d.path
        );
        let streams = d.responses.iter().any(|(_, r)| matches!(r, Resp::Events));
        assert_eq!(
            streams,
            !d.events.is_empty(),
            "{} {}: events and the stream response go together",
            d.method,
            d.path
        );
        if d.paged {
            let names: Vec<_> = d.query.iter().map(|p| p.name).collect();
            assert!(
                names.contains(&"limit") && names.contains(&"cursor"),
                "{} {}",
                d.method,
                d.path
            );
        }
        for code in d.errors {
            assert!(
                kubeclaw_coordinator::admin::codes::status_of(code).is_some(),
                "{} {}: `{code}` is not a registered code",
                d.method,
                d.path
            );
        }
    }
}

#[test]
fn every_declared_schema_compiles_and_every_reference_resolves() {
    let errors = openapi::check::compile_errors();
    assert!(errors.is_empty(), "{errors:#?}");
    let doc = openapi::document();
    let components = doc["components"]["schemas"].as_object().unwrap();
    let text = doc.to_string();
    let mut dangling = BTreeSet::new();
    for part in text.split("#/components/schemas/").skip(1) {
        let name: String = part
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric())
            .collect();
        if !components.contains_key(&name) {
            dangling.insert(name);
        }
    }
    assert!(
        dangling.is_empty(),
        "references to components that do not exist: {dangling:?}"
    );
    let unused: Vec<_> = components
        .keys()
        .filter(|k| {
            !text.contains(&format!("#/components/schemas/{k}\""))
                && !["Timestamp"].contains(&k.as_str())
        })
        .collect();
    // Every component is referenced (the one exception, `Timestamp`, is the named type of `ts()`, which inlines it); a new unused one is a
    // dead declaration.
    assert!(
        unused.is_empty(),
        "components nothing references: {unused:?}"
    );
}

#[test]
fn the_document_has_the_extensions_and_unique_operation_ids() {
    let doc = openapi::document();
    assert_eq!(doc["openapi"], "3.1.0");
    let mut ids = BTreeSet::new();
    let mut v1 = 0;
    for (path, item) in doc["paths"].as_object().unwrap() {
        for (method, op) in item.as_object().unwrap() {
            let stability = op["x-kubeclaw-stability"].as_str().unwrap();
            assert_eq!(
                stability,
                if path.starts_with("/v1/") {
                    "stable"
                } else {
                    "may-change"
                },
                "{method} {path}"
            );
            assert!(op["x-kubeclaw-access"].is_string(), "{method} {path}");
            if op.get("x-kubeclaw-schema").is_none() {
                assert!(
                    ids.insert(op["operationId"].as_str().unwrap().to_string()),
                    "{method} {path}: duplicate operationId"
                );
                assert!(
                    op["responses"].as_object().unwrap().len() > 1,
                    "{method} {path}"
                );
            }
            v1 += usize::from(path.starts_with("/v1/"));
        }
    }
    assert!(
        v1 >= 40,
        "the document should describe the /v1 surface, found {v1} operations"
    );
    for stream in [
        "/v1/approval-events",
        "/v1/activity/events",
        "/v1/agent-runs/{id}/events",
    ] {
        assert!(
            doc["paths"][stream]["get"]["x-kubeclaw-events"]["snapshot"].is_object(),
            "{stream}"
        );
    }
}

// ---------------------------------------------------------------------------------------------------------------------------------
// With a server

struct Env {
    addr: std::net::SocketAddr,
    http: reqwest::Client,
    _guard: kubeclaw_test_support::Guard,
    pool: PgPool,
}

async fn env() -> Env {
    let (pool, guard) = kubeclaw_test_support::fresh_db().await;
    let state = AdminState::new(
        Arc::new(LocalAuthenticator::new(pool.clone())) as Arc<dyn Authenticator>,
        Arc::new(SqlPolicyEngine::new(pool.clone())) as Arc<dyn PolicyEngine>,
        pool.clone(),
        Arc::new(Catalog::default()),
        Arc::new(ConnectionRegistry::new()),
        KeyRing::generate("k1"),
        Arc::new(kubeclaw_coordinator::turn::control::TurnControl::default()),
        kubeclaw_coordinator::admin::ChannelVerifiers::all_for_tests(),
        kubeclaw_coordinator::admin::AgentLimits::default_for_tests(),
    )
    .with_agent_run_api_enabled(true);
    let app = admin_router(Arc::new(state));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .unwrap();
    });
    Env {
        addr,
        http: reqwest::Client::new(),
        _guard: guard,
        pool,
    }
}

impl Env {
    /// A session of an operator (`admin:*`).
    async fn root(&self) -> String {
        let Ok(kubeclaw_store::rbac::CreateUserOutcome::Created(root)) =
            kubeclaw_store::rbac::create_user(&self.pool, "root", Some("correct horse battery"))
                .await
        else {
            panic!("the operator was not created")
        };
        let id = Uuid::new_v4();
        sqlx::query("INSERT INTO role (id, name) VALUES ($1, 'everything')")
            .bind(id)
            .execute(&self.pool)
            .await
            .unwrap();
        for (verb, resource) in [
            ("read", "*"),
            ("admin", "*"),
            ("invoke", "*"),
            ("read", "admin:*"),
            ("admin", "admin:*"),
        ] {
            sqlx::query(
                "INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, $2, $3)",
            )
            .bind(id)
            .bind(verb)
            .bind(resource)
            .execute(&self.pool)
            .await
            .unwrap();
        }
        sqlx::query(
            "INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, 'user', $2)",
        )
        .bind(id)
        .bind(root.0.to_string())
        .execute(&self.pool)
        .await
        .unwrap();
        let r = self
            .http
            .post(format!("http://{}/v1/session", self.addr))
            .json(
                &json!({"type": "local", "username": "root", "password": "correct horse battery"}),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 201);
        r.json::<Value>().await.unwrap()["token"]
            .as_str()
            .unwrap()
            .to_string()
    }

    async fn call(
        &self,
        method: &str,
        path: &str,
        query: &str,
        token: &str,
        body: Option<Value>,
    ) -> (u16, Value) {
        let url = format!("http://{}{}{}", self.addr, path, query);
        let mut r = self
            .http
            .request(Method::from_bytes(method.as_bytes()).unwrap(), url)
            .bearer_auth(token);
        if let Some(b) = body {
            r = r.json(&b);
        }
        let resp = r.send().await.unwrap();
        let status = resp.status().as_u16();
        let is_stream = resp
            .headers()
            .get("content-type")
            .is_some_and(|v| v.to_str().unwrap_or("").starts_with("text/event-stream"));
        if is_stream {
            return (status, Value::Null);
        }
        (
            status,
            serde_json::from_str(&resp.text().await.unwrap()).unwrap_or(Value::Null),
        )
    }
}

impl Env {
    /// The parameters a route's strict query accepts, as the route reports them on an `unknown_parameter` answer (test builds send them in
    /// `x-kubeclaw-expected-parameters`); `None` when the route answered something else first (a gate, a missing resource, a stream).
    async fn accepted_parameters(
        &self,
        method: &str,
        path: &str,
        token: &str,
    ) -> Option<Vec<String>> {
        let url = format!("http://{}{}?zz_not_a_parameter=1", self.addr, path);
        let resp = self
            .http
            .request(Method::from_bytes(method.as_bytes()).unwrap(), url)
            .bearer_auth(token)
            .send()
            .await
            .unwrap();
        let header = resp
            .headers()
            .get("x-kubeclaw-expected-parameters")?
            .to_str()
            .ok()?
            .to_string();
        Some(
            header
                .split(',')
                .filter(|n| !n.is_empty())
                .map(str::to_string)
                .collect(),
        )
    }
}

fn concrete(path: &str, id: &Uuid) -> String {
    path.split('/')
        .map(|s| {
            if s.starts_with(':') {
                id.to_string()
            } else {
                s.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// A route declared without a request body must refuse one (`400 unexpected_body`): otherwise the declaration is missing its body.
#[tokio::test]
async fn a_route_declared_without_a_body_refuses_one_and_one_with_a_body_reads_it() {
    let e = env().await;
    let token = e.root().await;
    let id = Uuid::new_v4();
    let mut wrong = Vec::new();
    for d in openapi::declared().iter().filter(|d| {
        !d.probe && matches!(d.method, "POST" | "PUT" | "PATCH") && d.path != "/v1/session"
    }) {
        let (status, v) = e
            .call(
                d.method,
                &concrete(d.path, &id),
                "",
                &token,
                Some(json!({"zz_not_a_field": 1})),
            )
            .await;
        let code = v["code"].as_str().unwrap_or_default();
        let refused_body = code == "unexpected_body";
        if d.body.is_none() != refused_body {
            wrong.push(format!(
                "{} {} -> {status} {code} {} (declared body: {})",
                d.method,
                d.path,
                v["message"],
                d.body.is_some()
            ));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Every declared query parameter is one the route accepts (never `400 unknown_parameter`). Routes behind a feature gate that answers first
/// are skipped; the traffic layer covers the rest wherever a test sends the parameter.
#[tokio::test]
async fn declared_query_parameters_are_accepted_by_the_route() {
    let e = env().await;
    let token = e.root().await;
    let id = Uuid::new_v4();
    let mut wrong = Vec::new();
    for d in openapi::declared()
        .iter()
        .filter(|d| !d.probe && d.method == "GET" && d.events.is_empty())
    {
        for p in &d.query {
            let (status, v) = e
                .call(
                    "GET",
                    &concrete(d.path, &id),
                    &format!("?{}=1", p.name),
                    &token,
                    None,
                )
                .await;
            if v["code"] == "unknown_parameter" {
                wrong.push(format!(
                    "GET {}?{}= -> {status} unknown_parameter",
                    d.path, p.name
                ));
            }
        }
        let (_, v) = e
            .call(
                "GET",
                &concrete(d.path, &id),
                "?zz_not_a_parameter=1",
                &token,
                None,
            )
            .await;
        let gated = matches!(
            v["code"].as_str(),
            Some("activity_disabled" | "agent_run_api_disabled")
        );
        if !gated && v["code"] != "unknown_parameter" && d.path != "/v1/session" {
            // a route answering before it reads its query (a missing resource) is fine; a 2xx would mean it ignores unknown parameters
            assert!(
                v["code"].is_string(),
                "GET {} accepted an unknown parameter",
                d.path
            );
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// The reverse of the test above: a route accepts EXACTLY the query parameters its declaration lists. In test builds a route answers
/// `unknown_parameter` with the names its strict query struct takes (`x-kubeclaw-expected-parameters`); they must equal the declared
/// ones. Routes that answer something else first (a feature gate, a stream, a missing resource) are listed in `UNPROBED`; the
/// traffic layer still checks them wherever a test sends a parameter, and the test above sends each declared name.
#[tokio::test]
async fn a_route_accepts_exactly_the_query_parameters_it_declares() {
    // Both answer `503 agent_run_api_unavailable` before they read their query while no run launcher is wired (this environment has none);
    // `caller_discovery` exercises them with one, and the traffic layer rejects an undeclared parameter on any 2xx exchange there.
    const UNPROBED: &[&str] = &["GET /v1/tools", "GET /v1/agent-profiles"];
    let e = env().await;
    let token = e.root().await;
    let id = Uuid::new_v4();
    let (mut wrong, mut unprobed) = (Vec::new(), Vec::new());
    for d in openapi::declared().iter().filter(|d| !d.probe) {
        let Some(mut accepted) = e
            .accepted_parameters(d.method, &concrete(d.path, &id), &token)
            .await
        else {
            unprobed.push(format!("{} {}", d.method, d.path));
            continue;
        };
        let mut declared: Vec<String> = d.query.iter().map(|p| p.name.to_string()).collect();
        accepted.sort();
        declared.sort();
        // A struct shared with another route may list a name this route refuses itself (`profile` on `GET /v1/tool-calls`): it is
        // undeclared and refused as `unknown_parameter`, which is the contract.
        let mut extra = Vec::new();
        for name in accepted.iter().filter(|n| !declared.contains(n)) {
            let (_, v) = e
                .call(
                    d.method,
                    &concrete(d.path, &id),
                    &format!("?{name}=1"),
                    &token,
                    None,
                )
                .await;
            if v["code"] != "unknown_parameter" {
                extra.push(name.clone());
            }
        }
        accepted.retain(|n| declared.contains(n) || extra.contains(n));
        if accepted != declared {
            wrong.push(format!(
                "{} {}: the route takes {accepted:?}, the declaration lists {declared:?}",
                d.method, d.path
            ));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    assert_eq!(
        unprobed, UNPROBED,
        "routes whose query parameters could not be probed"
    );
}

#[tokio::test]
async fn the_document_route_serves_the_document_with_validators() {
    let e = env().await;
    let token = e.root().await;
    let url = format!("http://{}/v1/openapi.json", e.addr);
    let get = |inm: Option<&str>| {
        let mut r = e.http.get(&url).bearer_auth(&token);
        if let Some(v) = inm {
            r = r.header("If-None-Match", v);
        }
        r.send()
    };
    let first = get(None).await.unwrap();
    assert_eq!(first.status(), 200);
    let tag = first.headers()["etag"].to_str().unwrap().to_string();
    assert_eq!(first.headers()["cache-control"], "private, no-cache");
    let body: Value = first.json().await.unwrap();
    assert_eq!(&body, openapi::document());
    for inm in [
        tag.clone(),
        format!("W/{tag}"),
        format!("\"other\", {tag}"),
        "*".to_string(),
    ] {
        let r = get(Some(&inm)).await.unwrap();
        assert_eq!(r.status(), 304, "If-None-Match: {inm}");
        assert_eq!(r.headers()["etag"].to_str().unwrap(), tag);
    }
    let r = get(Some("\"other\"")).await.unwrap();
    assert_eq!(r.status(), 200);
}

/// The generic codes are attached only where they can occur, so "the code is generic or listed by the route" is a real check.
#[test]
fn generic_codes_are_attached_only_where_they_can_occur() {
    let has = |method: &str, path: &str, code: &str| {
        let d = openapi::find(method, path).unwrap_or_else(|| panic!("{method} {path}"));
        openapi::codes_for(d, openapi::is_public(d)).contains(&code)
    };
    // `invalid_id` needs an `:id` path parameter.
    assert!(has("GET", "/v1/approvals/:id", "invalid_id"));
    assert!(!has("GET", "/v1/approvals", "invalid_id"));
    assert!(!has("GET", "/v1/session", "invalid_id"));
    // Body codes only on body routes, `unexpected_body` only on bodiless non-GET routes, paging codes only on paged routes.
    assert!(has("POST", "/v1/approvals/:id/decision", "invalid_json"));
    assert!(!has("GET", "/v1/approvals", "invalid_json"));
    assert!(!has("GET", "/v1/approvals", "unexpected_body"));
    assert!(has("GET", "/v1/approvals", "invalid_limit"));
    assert!(!has("GET", "/v1/approvals/:id", "invalid_cursor"));
    assert!(has("GET", "/v1/approvals/:id", "unknown_parameter"));
    assert!(!has("GET", "/v1/approvals/:id", "duplicate_parameter"));
    assert!(has("GET", "/v1/approvals", "duplicate_parameter"));
    assert!(!has("GET", "/v1/approvals", "missing_parameter"));
    // Every body-less non-GET route may refuse a body.
    for d in openapi::declared().iter().filter(|d| !d.probe) {
        let codes = openapi::codes_for(d, openapi::is_public(d));
        assert_eq!(
            codes.contains(&"unexpected_body"),
            (d.body.is_none() && d.method != "GET") || d.errors.contains(&"unexpected_body"),
            "{} {}",
            d.method,
            d.path
        );
        let takes_id = d.path.split('/').any(|s| s == ":id");
        let own = d.errors.contains(&"invalid_id") || d.query.iter().any(|p| p.name == "id");
        assert_eq!(
            codes.contains(&"invalid_id"),
            takes_id || own,
            "{} {}",
            d.method,
            d.path
        );
    }
}
