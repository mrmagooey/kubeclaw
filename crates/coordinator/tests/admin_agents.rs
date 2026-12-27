//! `/admin/agent-profiles*` and `/admin/agent-runs*` (docs/specs/2026-11-21-v2-subagents.md 4.2 and Q18).
mod common;

use common::admin_http::{admin_with, get_json, manifest, put as put_capability, Admin};
use common::http_login;
use kubeclaw_broker::{Catalog, KeyRing};
use kubeclaw_coordinator::admin::AgentLimits;
use serde_json::{json, Value};
use uuid::Uuid;

const PROFILES: &[(&str, &str)] = &[("admin", "admin:agent_profiles")];

fn profile() -> Value {
    json!({"description": "Looks things up", "system_prompt": "Be brief.", "tools": ["*"]})
}

async fn put_profile(a: &Admin, name: &str, body: &Value) -> (u16, Value) {
    let r = a
        .client
        .put(format!("http://{}/admin/agent-profiles/{name}", a.addr))
        .bearer_auth(&a.token)
        .json(body)
        .send()
        .await
        .unwrap();
    (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
}

async fn send(a: &Admin, method: reqwest::Method, path: &str) -> u16 {
    a.client
        .request(method, format!("http://{}{path}", a.addr))
        .bearer_auth(&a.token)
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

#[tokio::test]
async fn profiles_require_admin_agent_profiles() {
    // A holder of every OTHER admin grant (and only read on this one for the mutation check) is refused.
    let other = admin_with(&[("admin", "admin:agent_runs"), ("admin", "admin:quota"), ("admin", "admin:capabilities")]).await;
    assert_eq!(get_json(&other, "/admin/agent-profiles").await.0, 403);
    assert_eq!(get_json(&other, "/admin/agent-profiles/general").await.0, 403);
    assert_eq!(put_profile(&other, "x", &profile()).await.0, 403);
    assert_eq!(send(&other, reqwest::Method::DELETE, "/admin/agent-profiles/general").await, 403);
    // The grant check runs before the lookup: a name that does not exist is 403, not 404.
    assert_eq!(get_json(&other, "/admin/agent-profiles/no_such_profile").await.0, 403);
    assert_eq!(send(&other, reqwest::Method::DELETE, "/admin/agent-profiles/no_such_profile").await, 403);

    // Read is enough for the GETs and not for the mutations.
    let reader = admin_with(&[("read", "admin:agent_profiles")]).await;
    let (st, list) = get_json(&reader, "/admin/agent-profiles").await;
    assert_eq!(st, 200);
    assert_eq!(list["items"][0]["name"], "general", "the seeded profile: {list}");
    assert_eq!(get_json(&reader, "/admin/agent-profiles/general").await.0, 200);
    let (st, err) = put_profile(&reader, "x", &profile()).await;
    assert_eq!((st, err["code"].as_str()), (403, Some("forbidden")));
    assert_eq!(send(&reader, reqwest::Method::DELETE, "/admin/agent-profiles/general").await, 403);
    assert_eq!(get_json(&reader, "/admin/agent-profiles/general").await.0, 200, "still there");

    // The unauthenticated caller gets 401.
    let r = reqwest::get(format!("http://{}/admin/agent-profiles", reader.addr)).await.unwrap();
    assert_eq!(r.status().as_u16(), 401);
}

#[tokio::test]
async fn put_creates_then_updates_with_201_then_200() {
    let a = admin_with(PROFILES).await;
    let (st, v) = put_profile(&a, "researcher", &profile()).await;
    assert_eq!(st, 201, "{v}");
    assert_eq!(v["name"], "researcher");
    assert_eq!(v["max_iterations"], 10);
    assert_eq!(v["timeout_secs"], 300);
    assert_eq!(v["default_deadline_secs"], 3600);
    assert_eq!(v["modes"], "both");
    assert_eq!(v["model"], Value::Null);
    assert_eq!(v["max_output_tokens"], Value::Null);
    assert!(v["warnings"] == serde_json::json!([]), "no warnings key when empty: {v}");

    let mut upd = profile();
    upd["description"] = json!("Looks things up, twice");
    upd["max_iterations"] = json!(3);
    upd["max_output_tokens"] = json!(1000);
    upd["modes"] = json!("foreground");
    let (st, v) = put_profile(&a, "researcher", &upd).await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["description"], "Looks things up, twice");
    let (st, got) = get_json(&a, "/admin/agent-profiles/researcher").await;
    assert_eq!(st, 200);
    assert_eq!((got["max_iterations"].clone(), got["max_output_tokens"].clone(), got["modes"].clone()), (json!(3), json!(1000), json!("foreground")));
    assert_eq!(send(&a, reqwest::Method::DELETE, "/admin/agent-profiles/researcher").await, 204);
    assert_eq!(get_json(&a, "/admin/agent-profiles/researcher").await.0, 404);
    // Repeating a delete (or deleting a name that never existed) is 204 too.
    assert_eq!(send(&a, reqwest::Method::DELETE, "/admin/agent-profiles/researcher").await, 204);
}

#[tokio::test]
async fn put_accepts_the_run_agent_opt_in_and_refuses_start_agent() {
    let a = admin_with(PROFILES).await;
    let mut body = profile();
    body["tools"] = json!(["kubeclaw/run_agent"]);
    let (st, v) = put_profile(&a, "nester", &body).await;
    assert_eq!(st, 201, "{v}");
    assert!(v["warnings"] == serde_json::json!([]), "no unmatched-tool warning for run_agent: {v}");
    body["tools"] = json!(["kubeclaw/start_agent"]);
    let (st, v) = put_profile(&a, "starter", &body).await;
    assert_eq!((st, v["field"].as_str()), (400, Some("tools")), "{v}");
}

#[tokio::test]
async fn put_returns_the_uses_warning_and_still_stores_the_profile() {
    let a = admin_with(&[("admin", "admin:agent_profiles"), ("admin", "admin:capabilities")]).await;
    assert_eq!(put_capability(&a, "zcap", &manifest("zcap", None)).await.0, 201);
    let mut y = manifest("ycap", None);
    y["uses"] = json!({"capabilities": ["zcap"]});
    let (st, v) = put_capability(&a, "ycap", &y).await;
    assert_eq!(st, 201, "{v}");
    let mut body = profile();
    body["tools"] = json!(["ycap__*"]);
    let (st, v) = put_profile(&a, "p", &body).await;
    assert_eq!(st, 201, "{v}");
    assert_eq!(
        v["warnings"],
        json!(["capability ycap calls capability zcap through /mcp, but no item of this profile selects a tool of zcap; such calls are refused in runs of this profile (KUBECLAW_GATEWAY_RUN_SCOPE=enforce)"])
    );
    assert_eq!(get_json(&a, "/admin/agent-profiles/p").await.1["tools"], json!(["ycap__*"]));
    body["tools"] = json!(["*"]);
    let (st, v) = put_profile(&a, "p", &body).await;
    assert_eq!((st, v["warnings"].clone()), (200, json!([])), "{v}");
}

#[tokio::test]
async fn put_warns_on_unmatched_tool_items() {
    let a = admin_with(&[
        ("admin", "admin:agent_profiles"),
        ("admin", "admin:capabilities"),
        ("admin", "admin:tools"),
    ])
    .await;
    let (st, v) = put_capability(&a, "search", &manifest("search", None)).await;
    assert_eq!(st, 201, "{v}");
    let tool = json!({
        "name": "http_get", "image": format!("registry.example/http_get@sha256:{}", "0".repeat(64)),
        "description": "d", "args_json_schema": {"type": "object"}, "credentials": [],
        "timeout_seconds": 30, "needs_workspace": false,
    });
    let r = a.client.put(format!("http://{}/admin/registry/tools/http_get", a.addr)).bearer_auth(&a.token).json(&tool).send().await.unwrap();
    assert!(r.status().is_success(), "{}", r.text().await.unwrap());

    let mut body = profile();
    body["tools"] = json!(["*", "http_get", "search__*", "search__query", "nope", "ghost__*", "ghost__x"]);
    let (st, v) = put_profile(&a, "p", &body).await;
    assert_eq!(st, 201, "a warning never refuses: {v}");
    let warnings: Vec<&str> = v["warnings"].as_array().unwrap().iter().map(|w| w.as_str().unwrap()).collect();
    assert_eq!(warnings.len(), 3, "{warnings:?}");
    for bad in ["\"nope\"", "\"ghost__*\"", "\"ghost__x\""] {
        assert!(warnings.iter().any(|w| w.contains(bad)), "{bad} in {warnings:?}");
    }
    // The stored profile keeps every item, warned or not.
    let (_, got) = get_json(&a, "/admin/agent-profiles/p").await;
    assert_eq!(got["tools"].as_array().unwrap().len(), 7);
}

#[tokio::test]
async fn put_refuses_bad_fields_by_name() {
    let a = admin_with(PROFILES).await;
    let long = |n: usize| "x".repeat(n);
    let with = |k: &str, v: Value| {
        let mut b = profile();
        b[k] = v;
        b
    };
    let cases: Vec<(&str, &str, Value)> = vec![
        ("p", "description", with("description", json!(""))),
        ("p", "description", with("description", json!(long(301)))),
        ("p", "description", with("description", json!("   "))),
        ("p", "description", with("description", json!("line\nbreak"))),
        ("p", "description", with("description", json!("nul\u{0}byte"))),
        ("p", "description", with("description", json!("c1\u{85}char"))),
        ("p", "description", with("description", json!("sep\u{2028}arator"))),
        ("p", "description", with("description", json!(7))),
        ("p", "system_prompt", with("system_prompt", json!(""))),
        ("p", "system_prompt", with("system_prompt", json!(long(32001)))),
        ("p", "tools", with("tools", json!((0..129).map(|i| format!("t{i}")).collect::<Vec<_>>()))),
        ("p", "tools", with("tools", json!(["ok", 5]))),
        ("p", "tools", with("tools", json!("*"))),
        ("p", "system_prompt", with("system_prompt", json!("nul\u{0}prompt"))),
        ("p", "tools", with("tools", json!(["ok", "nul\u{0}tool"]))),
        ("p", "tools", with("tools", json!([long(129)]))),
        ("p", "tools", with("tools", json!(["x/y"]))),
        ("p", "tools", with("tools", json!(["a.b"]))),
        ("p", "tools", with("tools", json!(["has space"]))),
        ("p", "tools", with("tools", json!(["a*b"]))),
        ("p", "tools", with("tools", json!(["__*"]))),
        ("p", "tools", with("tools", json!([""]))),
        ("p", "tools", with("tools", json!(["dup", "dup"]))),
        ("p", "max_iterations", with("max_iterations", json!(0))),
        // The default operator ceiling (`KUBECLAW_AGENT_MAX_ITERATIONS`) is 25.
        ("p", "max_iterations", with("max_iterations", json!(26))),
        ("p", "max_iterations", with("max_iterations", json!("3"))),
        ("p", "max_output_tokens", with("max_output_tokens", json!(0))),
        ("p", "max_output_tokens", with("max_output_tokens", json!(4097))),
        ("p", "timeout_secs", with("timeout_secs", json!(9))),
        ("p", "timeout_secs", with("timeout_secs", json!(601))),
        ("p", "default_deadline_secs", with("default_deadline_secs", json!(29))),
        ("p", "default_deadline_secs", with("default_deadline_secs", json!(86401))),
        ("p", "modes", with("modes", json!("sometimes"))),
        ("p", "model", with("model", json!(5))),
        ("p", "name", with("name", json!("other"))),
        ("Bad", "name", profile()),
        ("a__b", "name", profile()),
        ("_a", "name", profile()),
        ("a-b", "name", profile()),
        ("n123456789012345678901234567890123456789012345678901234567890x", "name", profile()),
        ("p", "surprise", with("surprise", json!(1))),
    ];
    for (name, field, body) in &cases {
        let (st, v) = put_profile(&a, name, body).await;
        assert_eq!((st, v["field"].as_str()), (400, Some(*field)), "{name} {body}: {v}");
    }
    let (st, v) = put_profile(&a, "p", &json!({"description": "d", "tools": []})).await;
    assert_eq!((st, v["field"].as_str()), (400, Some("system_prompt")), "{v}");
    let (st, v) = put_profile(&a, "p", &json!({"system_prompt": "s", "tools": []})).await;
    assert_eq!((st, v["field"].as_str()), (400, Some("description")), "{v}");
    let (st, v) = put_profile(&a, "p", &json!({"description": "d", "system_prompt": "s"})).await;
    assert_eq!((st, v["field"].as_str()), (400, Some("tools")), "{v}");
    // The boundary values are accepted: the rejections above are about the property under test only.
    let mixed = with("tools", json!(["Bad-Name", "cap__search-docs", "cap__listFiles", "cap-x__*"]));
    assert_eq!(put_profile(&a, "mixed", &mixed).await.0, 201, "model-visible names are [A-Za-z0-9_-]");
    let edge = json!({
        "description": long(300), "system_prompt": long(32000), "tools": (0..127).map(|i| format!("t{i}")).chain([long(128)]).collect::<Vec<_>>(),
        "max_iterations": 25, "max_output_tokens": 4096, "timeout_secs": 600, "default_deadline_secs": 86400, "modes": "background",
    });
    assert_eq!(put_profile(&a, "edge", &edge).await.0, 201);
    assert_eq!(put_profile(&a, &"n".repeat(61), &profile()).await.0, 201);
    let lows = json!({"description": "d", "system_prompt": "s", "tools": [], "max_iterations": 1, "max_output_tokens": 1,
        "timeout_secs": 10, "default_deadline_secs": 30});
    assert_eq!(put_profile(&a, "lows", &lows).await.0, 201);
    let (_, list) = get_json(&a, "/admin/agent-profiles").await;
    assert_eq!(list["items"].as_array().unwrap().len(), 5, "general + the four accepted: {list}");
}

#[tokio::test]
async fn put_refuses_a_model_not_allowed() {
    let a = admin_with(PROFILES).await;
    let mut b = profile();
    b["model"] = json!("coordinator-model");
    assert_eq!(put_profile(&a, "coord", &b).await.0, 201, "the coordinator model is always allowed");
    b["model"] = json!("allowed-model");
    let (st, v) = put_profile(&a, "other", &b).await;
    assert_eq!((st, v["field"].as_str()), (400, Some("model")), "not allowed by default: {v}");

    // The same body on a server whose KUBECLAW_GATEWAY_ALLOWED_MODELS lists it.
    let addr = spawn_admin_server_with_limits(&a, AgentLimits {
        coordinator_model: "coordinator-model".into(),
        allowed_models: vec!["allowed-model".into()],
        max_output_tokens: 4096,
        thinking_budget_tokens: None,
        max_iterations: 25,
    })
    .await;
    let token = http_login(addr, "admin", "admin password 123").await;
    let r = a.client.put(format!("http://{addr}/admin/agent-profiles/other")).bearer_auth(&token).json(&b).send().await.unwrap();
    assert_eq!(r.status().as_u16(), 201);
    // And the configured output ceiling is the server's, not a constant.
    let mut hi = profile();
    hi["max_output_tokens"] = json!(4097);
    let r = a.client.put(format!("http://{addr}/admin/agent-profiles/hi")).bearer_auth(&token).json(&hi).send().await.unwrap();
    assert_eq!(r.status().as_u16(), 400);
}

#[tokio::test]
async fn put_follows_the_operator_iteration_ceiling() {
    let a = admin_with(PROFILES).await;
    let addr = spawn_admin_server_with_limits(&a, AgentLimits {
        coordinator_model: "coordinator-model".into(),
        allowed_models: vec![],
        max_output_tokens: 4096,
        thinking_budget_tokens: None,
        max_iterations: 100,
    })
    .await;
    let token = http_login(addr, "admin", "admin password 123").await;
    let put_n = |n: i64| {
        let mut b = profile();
        b["max_iterations"] = json!(n);
        let url = format!("http://{addr}/admin/agent-profiles/lim");
        let (client, token) = (a.client.clone(), token.clone());
        async move { client.put(url).bearer_auth(token).json(&b).send().await.unwrap() }
    };
    assert_eq!(put_n(100).await.status().as_u16(), 201, "accepted up to the raised ceiling");
    assert_eq!(put_n(101).await.status().as_u16(), 400);
}

/// A second admin server on the same database with other limits (the `admin` login of `a` works against it too).
async fn spawn_admin_server_with_limits(a: &Admin, limits: AgentLimits) -> std::net::SocketAddr {
    use kubeclaw_coordinator::{admin_router, AdminState, ConnectionRegistry, LocalAuthenticator};
    use kubeclaw_policy::SqlPolicyEngine;
    use std::sync::Arc;
    let state = Arc::new(
        AdminState::new(
            Arc::new(LocalAuthenticator::new(a.pool.clone())),
            Arc::new(SqlPolicyEngine::new(a.pool.clone())),
            a.pool.clone(),
            Arc::new(Catalog::default()),
            Arc::new(ConnectionRegistry::new()),
            KeyRing::generate("k1"),
            Arc::new(kubeclaw_coordinator::turn::control::TurnControl::default()),
            kubeclaw_coordinator::admin::ChannelVerifiers::all_for_tests(),
            limits,
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, admin_router(state)).await.unwrap() });
    addr
}

#[tokio::test]
async fn twenty_first_put_is_409() {
    let a = admin_with(PROFILES).await;
    // `general` is seeded: 19 more fill the table.
    for i in 0..19 {
        assert_eq!(put_profile(&a, &format!("p{i}"), &profile()).await.0, 201, "profile {i}");
    }
    let (st, v) = put_profile(&a, "one_too_many", &profile()).await;
    assert_eq!((st, v["code"].as_str()), (409, Some("limit_reached")), "{v}");
    assert_eq!(get_json(&a, "/admin/agent-profiles/one_too_many").await.0, 404, "nothing written");
    // Updating one at the cap is still allowed, and a delete frees a slot.
    assert_eq!(put_profile(&a, "p0", &profile()).await.0, 200);
    assert_eq!(send(&a, reqwest::Method::DELETE, "/admin/agent-profiles/p1").await, 204);
    assert_eq!(put_profile(&a, "one_too_many", &profile()).await.0, 201);
}

async fn run_for(a: &Admin, user: Uuid, conv: Uuid, profile: &str, status: kubeclaw_store::agent_run::RunStatus) -> Uuid {
    use kubeclaw_store::agent_run::{self, NewRun, StartedBy};
    agent_run::insert(
        &a.pool,
        &NewRun {
            chain_depth: 0,
            started_by: StartedBy::Model,
            started_via: None,
            approval_reachable: false,
            run_depth: 0,
            parent_run_id: None,
            api_key: None,
            attachments: vec![],
            id: None,
            profile: profile.into(),
            mode: "foreground".into(),
            principal: user,
            conversation_id: conv,
            channel_instance_id: "c1".into(),
            conversation_ref: "room".into(),
            parent_turn_id: "t1".into(),
            parent_tool_use_id: "tu1".into(),
            task_id: None,
            status,
            profile_snapshot: json!({"name": profile, "system_prompt": "secret prompt"}),
            effective_tools: json!(["a"]),
            model: None,
            task_text: "do the thing".into(),
        }, uuid::Uuid::from_u128(1), std::time::Duration::from_secs(60), None
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn runs_require_admin_agent_runs() {
    let a = admin_with(&[("admin", "admin:agent_profiles"), ("admin", "admin:tasks")]).await;
    let id = Uuid::new_v4();
    assert_eq!(get_json(&a, "/admin/agent-runs").await.0, 403);
    assert_eq!(get_json(&a, &format!("/admin/agent-runs/{id}")).await.0, 403);
    let r = reqwest::get(format!("http://{}/admin/agent-runs", a.addr)).await.unwrap();
    assert_eq!(r.status().as_u16(), 401);
    let reader = admin_with(&[("read", "admin:agent_runs")]).await;
    assert_eq!(get_json(&reader, "/admin/agent-runs").await.0, 200);
    let (st, v) = get_json(&reader, &format!("/admin/agent-runs/{id}")).await;
    assert_eq!((st, v["code"].as_str()), (404, Some("not_found")));
    assert_eq!(get_json(&reader, "/admin/agent-runs/not-a-uuid").await.0, 400);
    // The runs grant does not open the profiles.
    assert_eq!(get_json(&reader, "/admin/agent-profiles").await.0, 403);
}

#[tokio::test]
async fn runs_list_filters_and_paginates() {
    use kubeclaw_store::agent_run::RunStatus;
    use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
    let a = admin_with(&[("read", "admin:agent_runs")]).await;
    insert_channel(&a.pool, "c1", "none").await;
    let alice = insert_user(&a.pool, "alice", None, "active").await;
    let bob = insert_user(&a.pool, "bob", None, "active").await;
    let mk_conv = |r: &'static str| {
        let pool = a.pool.clone();
        async move {
            sqlx::query_scalar::<_, Uuid>(
                "INSERT INTO conversation (id, channel_instance_id, conversation_ref) VALUES (gen_random_uuid(), 'c1', $1) RETURNING id",
            )
            .bind(r)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    let (c1, c2) = (mk_conv("r1").await, mk_conv("r2").await);
    let r1 = run_for(&a, alice, c1, "general", RunStatus::Running).await;
    let r2 = run_for(&a, alice, c1, "other", RunStatus::Running).await;
    let r3 = run_for(&a, bob, c2, "general", RunStatus::Running).await;
    let r4 = run_for(&a, alice, c1, "general", RunStatus::Running).await;
    sqlx::query("UPDATE agent_run SET status = 'failed', ended_at = now() WHERE id = $1").bind(r4).execute(&a.pool).await.unwrap();
    let ids = |v: &Value| -> Vec<String> { v["items"].as_array().unwrap().iter().map(|i| i["id"].as_str().unwrap().to_string()).collect() };
    let s = |u: Uuid| u.to_string();

    // Newest first, whole list.
    let (st, all) = get_json(&a, "/admin/agent-runs").await;
    assert_eq!(st, 200);
    assert_eq!(ids(&all), vec![s(r4), s(r3), s(r2), s(r1)]);
    assert_eq!(all["next_cursor"], Value::Null);
    assert!(all["items"][0].get("task_text").is_none() && all["items"][0].get("profile_snapshot").is_none(), "a list row is a summary");

    // Pagination: limit 3 leaves a cursor, the second page ends it, no overlap.
    let (_, p1) = get_json(&a, "/admin/agent-runs?limit=3").await;
    assert_eq!(ids(&p1), vec![s(r4), s(r3), s(r2)]);
    let cursor = p1["next_cursor"].as_str().expect("a cursor");
    let (_, p2) = get_json(&a, &format!("/admin/agent-runs?limit=3&cursor={cursor}")).await;
    assert_eq!(ids(&p2), vec![s(r1)]);
    assert_eq!(p2["next_cursor"], Value::Null);
    assert_eq!(get_json(&a, "/admin/agent-runs?cursor=garbage").await.0, 400);
    assert_eq!(get_json(&a, "/admin/agent-runs?limit=0").await.0, 400);

    // Each filter alone, and combined.
    assert_eq!(ids(&get_json(&a, "/admin/agent-runs?user=bob").await.1), vec![s(r3)]);
    assert_eq!(ids(&get_json(&a, &format!("/admin/agent-runs?conversation={c2}")).await.1), vec![s(r3)]);
    assert_eq!(ids(&get_json(&a, "/admin/agent-runs?status=failed").await.1), vec![s(r4)]);
    assert_eq!(ids(&get_json(&a, "/admin/agent-runs?profile=other").await.1), vec![s(r2)]);
    assert_eq!(ids(&get_json(&a, &format!("/admin/agent-runs?user=alice&conversation={c1}&status=running&profile=general")).await.1), vec![s(r1)]);
    assert_eq!(get_json(&a, "/admin/agent-runs?user=nobody").await.0, 404);
    assert_eq!(get_json(&a, "/admin/agent-runs?status=weird").await.0, 400);
    assert_eq!(get_json(&a, "/admin/agent-runs?conversation=nope").await.0, 400);

    // One run in full.
    let (st, one) = get_json(&a, &format!("/admin/agent-runs/{r2}")).await;
    assert_eq!(st, 200);
    assert_eq!(one["task"], "do the thing");
    assert_eq!(one["profile_snapshot"]["system_prompt"], "secret prompt");
    assert_eq!(one["effective_tools"], json!(["a"]));
    assert_eq!(one["status"], "running");
}

#[tokio::test]
async fn admin_run_view_shows_nesting_lineage() {
    use kubeclaw_store::agent_run::RunStatus;
    use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
    let a = admin_with(&[("read", "admin:agent_runs")]).await;
    insert_channel(&a.pool, "c1", "none").await;
    let alice = insert_user(&a.pool, "alice", None, "active").await;
    let conv: Uuid = sqlx::query_scalar(
        "INSERT INTO conversation (id, channel_instance_id, conversation_ref) VALUES (gen_random_uuid(), 'c1', 'room') RETURNING id",
    )
    .fetch_one(&a.pool)
    .await
    .unwrap();
    let parent = run_for(&a, alice, conv, "general", RunStatus::Running).await;
    let child = run_for(&a, alice, conv, "general", RunStatus::Running).await;
    sqlx::query("UPDATE agent_run SET run_depth = 1, parent_run_id = $2 WHERE id = $1").bind(child).bind(parent).execute(&a.pool).await.unwrap();
    let (_, p) = get_json(&a, &format!("/admin/agent-runs/{parent}")).await;
    assert_eq!((p["run_depth"].clone(), p["parent_run_id"].clone()), (json!(0), Value::Null));
    let (_, c) = get_json(&a, &format!("/admin/agent-runs/{child}")).await;
    assert_eq!((c["run_depth"].clone(), c["parent_run_id"].clone()), (json!(1), json!(parent.to_string())));
}

#[tokio::test]
async fn admin_run_view_lists_passed_attachments() {
    use kubeclaw_store::agent_run::{self, NewRun, RunAttachment, RunStatus, StartedBy};
    use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
    let a = admin_with(&[("read", "admin:agent_runs")]).await;
    insert_channel(&a.pool, "c1", "none").await;
    let alice = insert_user(&a.pool, "alice", None, "active").await;
    let conv: Uuid = sqlx::query_scalar(
        "INSERT INTO conversation (id, channel_instance_id, conversation_ref) VALUES (gen_random_uuid(), 'c1', 'room') RETURNING id",
    )
    .fetch_one(&a.pool)
    .await
    .unwrap();
    let att = RunAttachment { handle: "att_aaaaaaaaaaaa".into(), sha256: "a".repeat(64), mime: "image/png".into(), size: 7, name: Some("x.png".into()) };
    let bare = run_for(&a, alice, conv, "general", RunStatus::Running).await;
    let with = agent_run::insert(
        &a.pool,
        &NewRun {
            chain_depth: 0,
            started_by: StartedBy::Model,
            started_via: None,
            approval_reachable: false,
            run_depth: 0,
            parent_run_id: None,
            api_key: None,
            attachments: vec![att.clone()],
            id: None,
            profile: "general".into(),
            mode: "foreground".into(),
            principal: alice,
            conversation_id: conv,
            channel_instance_id: "c1".into(),
            conversation_ref: "room".into(),
            parent_turn_id: "t1".into(),
            parent_tool_use_id: "tu2".into(),
            task_id: None,
            status: RunStatus::Running,
            profile_snapshot: json!({"name": "general"}),
            effective_tools: json!([]),
            model: None,
            task_text: "look".into(),
        }, uuid::Uuid::from_u128(1), std::time::Duration::from_secs(60), None
    )
    .await
    .unwrap();
    let (st, v) = get_json(&a, &format!("/admin/agent-runs/{with}")).await;
    assert_eq!(st, 200);
    assert_eq!(
        v["attachments"],
        json!([{"handle": "att_aaaaaaaaaaaa", "sha256": "a".repeat(64), "mime": "image/png", "size": 7, "name": "x.png"}])
    );
    let (_, v) = get_json(&a, &format!("/admin/agent-runs/{bare}")).await;
    assert_eq!(v["attachments"], json!([]), "a run given nothing lists an empty array");
    assert_eq!((v["started_by"].as_str(), v["started_via"].clone()), (Some("model"), json!(null)), "G10: the view shows the starter");
}

#[tokio::test]
async fn thinking_budget_is_validated_stored_viewed_and_warned() {
    let a = admin_with(PROFILES).await;
    let addr = spawn_admin_server_with_limits(
        &a,
        AgentLimits {
            coordinator_model: "coordinator-model".into(),
            allowed_models: vec![],
            max_output_tokens: 8192,
            thinking_budget_tokens: Some(4000),
            max_iterations: 25,
        },
    )
    .await;
    let token = http_login(addr, "admin", "admin password 123").await;
    let put = |name: &'static str, body: Value| {
        let (client, token) = (a.client.clone(), token.clone());
        async move {
            let r = client.put(format!("http://{addr}/admin/agent-profiles/{name}")).bearer_auth(&token).json(&body).send().await.unwrap();
            (r.status().as_u16(), r.json::<Value>().await.unwrap_or(Value::Null))
        }
    };
    let with = |t: Value, max: Option<i64>| {
        let mut b = profile();
        b["thinking_budget_tokens"] = t;
        if let Some(m) = max {
            b["max_output_tokens"] = json!(m);
        }
        b
    };
    // Inherit: null in the view, no warning when the deployment budget fits.
    let (st, v) = put("p", profile()).await;
    assert_eq!(st, 201);
    assert!(v["thinking_budget_tokens"].is_null() && v["warnings"] == serde_json::json!([]), "{v}");
    // A budget stored and viewed.
    let (st, v) = put("p", with(json!(2048), None)).await;
    assert_eq!((st, v["thinking_budget_tokens"].clone()), (200, json!(2048)), "{v}");
    let (_, v) = put("p", with(json!(0), None)).await;
    assert_eq!(v["thinking_budget_tokens"], json!(0));
    // Bad values name the field.
    for bad in [json!(-1), json!(1023), json!(8192), json!("x"), json!(true), json!(2048.5)] {
        let (st, v) = put("p", with(bad.clone(), None)).await;
        assert_eq!((st, v["field"].as_str()), (400, Some("thinking_budget_tokens")), "{bad}: {v}");
    }
    let (st, v) = put("p", with(json!(2000), Some(2000))).await;
    assert_eq!((st, v["field"].as_str()), (400, Some("thinking_budget_tokens")), "{v}");
    // A profile limit of 1024 or less leaves no valid positive budget: the message says only null or 0 are allowed, never an empty range.
    for max in [1024, 100] {
        let (st, v) = put("p", with(json!(2000), Some(max))).await;
        assert_eq!((st, v["field"].as_str()), (400, Some("thinking_budget_tokens")), "{max}: {v}");
        let text = v.to_string();
        assert!(text.contains("must be null (inherit the deployment budget) or 0 (off)") && !text.contains("from 1024 to"), "{max}: {v}");
    }
    // With room, the message names the range.
    let (_, v) = put("p", with(json!(2000), Some(2000))).await;
    assert!(v.to_string().contains("an integer from 1024 to 1999"), "{v}");
    // Inherit with a deployment budget that does not fit the profile's own limit: the exact warning.
    let (st, v) = put("small", with(json!(null), Some(4000))).await;
    assert_eq!(st, 201);
    assert_eq!(
        v["warnings"],
        json!(["this profile inherits a thinking budget that does not fit its max_output_tokens; its runs will not think"]),
        "{v}"
    );
    let (_, v) = put("small", with(json!(0), Some(4000))).await;
    assert!(v["warnings"] == serde_json::json!([]), "an explicit off never warns: {v}");
}

// ------------------------------------------------------------------------------------------------ capability-started runs (admin views)

/// A running `capability` parent task `ext` of `alice` on `c1`, and a helper to hang runs under it.
async fn parent_task_row(pool: &sqlx::PgPool, alice: Uuid, ext: &str) -> (Uuid, Uuid) {
    let conv: Uuid = sqlx::query_scalar("SELECT id FROM conversation WHERE conversation_ref = 'room'").fetch_one(pool).await.unwrap();
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO task (id, source, capability, external_id, external_key, principal, channel_instance_id, conversation_ref, \
         conversation_id, origin_turn_id, description, deadline_at) \
         VALUES ($1, 'capability', 'echo', $2, $2, $3, 'c1', 'room', $4, 't0', 'parent', now() + interval '2 hours')",
    )
    .bind(id)
    .bind(ext)
    .bind(alice)
    .bind(conv)
    .execute(pool)
    .await
    .unwrap();
    (id, conv)
}

/// A background run of `alice` with its own task row (a child of `parent` when given), started by `by`/`via`.
async fn bg_run(
    pool: &sqlx::PgPool,
    alice: Uuid,
    conv: Uuid,
    parent: Option<Uuid>,
    by: kubeclaw_store::agent_run::StartedBy,
    via: Option<&str>,
) -> Uuid {
    use kubeclaw_store::agent_run::{self, NewRun, RunStatus};
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO task (id, source, capability, external_id, external_key, principal, channel_instance_id, conversation_ref, \
         conversation_id, origin_turn_id, description, deadline_at, parent_task_id) \
         VALUES ($1, 'agent', 'general', $2, $2, $3, 'c1', 'room', $4, 't0', 'child', now() + interval '1 hour', $5)",
    )
    .bind(id)
    .bind(format!("agent:{id}"))
    .bind(alice)
    .bind(conv)
    .bind(parent)
    .execute(pool)
    .await
    .unwrap();
    agent_run::insert(
        pool,
        &NewRun {
            chain_depth: 0,
            started_by: by,
            started_via: via.map(str::to_string),
            approval_reachable: false,
            run_depth: 0,
            parent_run_id: None,
            api_key: None,
            attachments: vec![],
            id: Some(id),
            profile: "general".into(),
            mode: "background".into(),
            principal: alice,
            conversation_id: conv,
            channel_instance_id: "c1".into(),
            conversation_ref: "room".into(),
            parent_turn_id: "t1".into(),
            parent_tool_use_id: String::new(),
            task_id: Some(id),
            status: RunStatus::Running,
            profile_snapshot: json!({"name": "general"}),
            effective_tools: json!([]),
            model: None,
            task_text: "work".into(),
        },
        Uuid::from_u128(1),
        std::time::Duration::from_secs(60),
        None,
    )
    .await
    .unwrap()
}

struct BgWorld {
    a: Admin,
    p1: Uuid,
    p2: Uuid,
    echo_run: Uuid,
    other_run: Uuid,
    model_run: Uuid,
    api_run: Uuid,
}

async fn bg_world() -> BgWorld {
    use kubeclaw_store::agent_run::StartedBy;
    use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
    let a = admin_with(&[("admin", "admin:agent_runs")]).await;
    insert_channel(&a.pool, "c1", "none").await;
    let alice = insert_user(&a.pool, "alice", None, "active").await;
    sqlx::query("INSERT INTO conversation (id, channel_instance_id, conversation_ref) VALUES (gen_random_uuid(), 'c1', 'room')")
        .execute(&a.pool)
        .await
        .unwrap();
    let (p1, conv) = parent_task_row(&a.pool, alice, "parent-1").await;
    let (p2, _) = parent_task_row(&a.pool, alice, "parent-2").await;
    let echo_run = bg_run(&a.pool, alice, conv, Some(p1), StartedBy::Capability, Some("capability:echo")).await;
    let other_run = bg_run(&a.pool, alice, conv, Some(p2), StartedBy::Capability, Some("capability:other")).await;
    let model_run = bg_run(&a.pool, alice, conv, None, StartedBy::Model, None).await;
    let api_run = bg_run(&a.pool, alice, conv, None, StartedBy::Api, None).await;
    BgWorld { a, p1, p2, echo_run, other_run, model_run, api_run }
}

fn ids(v: &Value) -> Vec<String> {
    let mut out: Vec<String> = v["items"].as_array().unwrap().iter().map(|i| i["id"].as_str().unwrap().to_string()).collect();
    out.sort();
    out
}

fn sorted(runs: &[Uuid]) -> Vec<String> {
    let mut out: Vec<String> = runs.iter().map(Uuid::to_string).collect();
    out.sort();
    out
}

#[tokio::test]
async fn admin_filters_capability_and_parent_task() {
    let w = bg_world().await;
    let (st, v) = get_json(&w.a, "/admin/agent-runs?capability=echo").await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(ids(&v), sorted(&[w.echo_run]), "only the echo capability's run");
    let (_, v) = get_json(&w.a, "/admin/agent-runs?capability=other").await;
    assert_eq!(ids(&v), sorted(&[w.other_run]));
    let (_, v) = get_json(&w.a, &format!("/admin/agent-runs?parent_task={}", w.p1)).await;
    assert_eq!(ids(&v), sorted(&[w.echo_run]));
    let (_, v) = get_json(&w.a, &format!("/admin/agent-runs?parent_task={}", w.p2)).await;
    assert_eq!(ids(&v), sorted(&[w.other_run]));
    let (_, v) = get_json(&w.a, "/admin/agent-runs").await;
    assert_eq!(ids(&v), sorted(&[w.echo_run, w.other_run, w.model_run, w.api_run]), "no filter: every run");
    let (_, v) = get_json(&w.a, "/admin/agent-runs?capability=nobody").await;
    assert!(ids(&v).is_empty(), "a valid name nothing started");

    let (st, v) = get_json(&w.a, "/admin/agent-runs?capability=Bad%20Name").await;
    assert_eq!((st, v["code"].as_str(), v["field"].as_str()), (400, Some("invalid_capability"), Some("capability")), "{v}");
    let (st, v) = get_json(&w.a, "/admin/agent-runs?parent_task=nope").await;
    assert_eq!((st, v["code"].as_str(), v["field"].as_str()), (400, Some("invalid_id"), Some("parent_task")), "{v}");
}

#[tokio::test]
async fn admin_views_show_parent_task_and_started_via() {
    let w = bg_world().await;
    let want = json!({"id": w.p1.to_string(), "external_id": "parent-1"});
    let (_, list) = get_json(&w.a, "/admin/agent-runs").await;
    let item = |id: Uuid| list["items"].as_array().unwrap().iter().find(|i| i["id"] == id.to_string()).unwrap().clone();
    assert_eq!(item(w.echo_run)["parent_task"], want);
    assert_eq!(item(w.echo_run)["started_via"], "capability:echo");
    assert_eq!(item(w.echo_run)["started_by"], "capability");
    for id in [w.model_run, w.api_run] {
        assert!(item(id).get("parent_task").is_some_and(Value::is_null), "a run that is not a child has parent_task null");
    }
    let (st, full) = get_json(&w.a, &format!("/admin/agent-runs/{}", w.echo_run)).await;
    assert_eq!(st, 200);
    assert_eq!(full["parent_task"], want);
    assert_eq!(full["started_via"], "capability:echo");
    let (_, full) = get_json(&w.a, &format!("/admin/agent-runs/{}", w.model_run)).await;
    assert!(full["parent_task"].is_null());
}

#[tokio::test]
async fn admin_deadline_shown_for_a_non_api_run() {
    let w = bg_world().await;
    for id in [w.echo_run, w.model_run] {
        let (_, v) = get_json(&w.a, &format!("/admin/agent-runs/{id}")).await;
        assert!(v["deadline_at"].is_string(), "the task's deadline shows on a non-API background run: {v}");
    }
    let (_, list) = get_json(&w.a, "/admin/agent-runs").await;
    assert!(list["items"].as_array().unwrap().iter().all(|i| i["deadline_at"].is_string()), "{list}");
}

async fn run_post(a: &Admin, path: &str) -> (u16, Value) {
    let r = a.client.post(format!("http://{}{path}", a.addr)).bearer_auth(&a.token).send().await.unwrap();
    (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
}

async fn set_note(a: &Admin, run: Uuid, note: &str) {
    sqlx::query("UPDATE task SET progress_note = $2, progress_at = '2026-12-01T10:00:00Z' WHERE id = $1")
        .bind(run)
        .bind(note)
        .execute(&a.pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn the_admin_run_view_shows_progress() {
    let w = bg_world().await;
    set_note(&w.a, w.echo_run, "step 2 of 5").await;
    let (_, list) = get_json(&w.a, "/admin/agent-runs").await;
    let item = |id: Uuid| list["items"].as_array().unwrap().iter().find(|i| i["id"] == id.to_string()).unwrap().clone();
    assert_eq!(item(w.echo_run)["progress"], "step 2 of 5");
    assert_eq!(item(w.echo_run)["progress_at"], "2026-12-01T10:00:00.000Z");
    let quiet = item(w.model_run);
    assert!(quiet["progress"].is_null() && quiet["progress_at"].is_null(), "{quiet}");
    assert!(quiet.as_object().unwrap().contains_key("progress"), "present as null");
    let (_, full) = get_json(&w.a, &format!("/admin/agent-runs/{}", w.echo_run)).await;
    assert_eq!(full["progress"], "step 2 of 5");
    assert_eq!(full["progress_at"], "2026-12-01T10:00:00.000Z");
    let (_, full) = get_json(&w.a, &format!("/admin/agent-runs/{}", w.model_run)).await;
    assert!(full["progress"].is_null() && full["progress_at"].is_null(), "{full}");
    let (st, v) = run_post(&w.a, &format!("/admin/agent-runs/{}/cancel", w.echo_run)).await;
    assert_eq!(st, 202, "{v}");
    assert_eq!(v["progress"], "step 2 of 5", "the cancel answer carries the progress: {v}");
}

#[tokio::test]
async fn a_tool_call_run_omits_progress() {
    let w = bg_world().await;
    set_note(&w.a, w.api_run, "secret-ish").await;
    sqlx::query("UPDATE agent_run SET profile = $2 WHERE id = $1")
        .bind(w.api_run)
        .bind(kubeclaw_store::agent_run::TOOL_CALL_PROFILE)
        .execute(&w.a.pool)
        .await
        .unwrap();
    let (_, list) = get_json(&w.a, "/admin/agent-runs").await;
    let listed = list["items"].as_array().unwrap().iter().find(|i| i["id"] == w.api_run.to_string()).unwrap().clone();
    let (_, full) = get_json(&w.a, &format!("/admin/agent-runs/{}", w.api_run)).await;
    let (_, cancelled) = run_post(&w.a, &format!("/admin/agent-runs/{}/cancel", w.api_run)).await;
    for v in [&listed, &full, &cancelled] {
        assert_eq!(v["kind"], "tool_call", "{v}");
        for k in ["progress", "progress_at", "task", "result_preview"] {
            assert!(!v.as_object().unwrap().contains_key(k), "a tool call run omits {k}: {v}");
        }
    }
}

#[tokio::test]
async fn the_run_list_reads_progress_in_one_query() {
    // The list handler reads the progress of its whole page with one `progress_of_runs` call; the store function takes every id.
    let w = bg_world().await;
    set_note(&w.a, w.echo_run, "a").await;
    set_note(&w.a, w.other_run, "b").await;
    let rows = kubeclaw_store::agent_run::progress_of_runs(&w.a.pool, &[w.echo_run, w.other_run, w.model_run, Uuid::new_v4()]).await.unwrap();
    let by: std::collections::HashMap<_, _> = rows.into_iter().map(|(id, n, _)| (id, n)).collect();
    assert_eq!(by.len(), 3, "one row per run that has a task");
    assert_eq!(by[&w.echo_run].as_deref(), Some("a"));
    assert_eq!(by[&w.other_run].as_deref(), Some("b"));
    assert_eq!(by[&w.model_run], None);
}
