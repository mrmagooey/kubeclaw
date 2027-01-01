//! Delegated access, cycle 2 (docs/specs/2026-12-05-v2-delegated-access.md D4-D6): `GET /v1/delegated/runs` and
//! `GET /v1/delegated/runs/:id` over API agent runs and direct tool calls. Runs are written through the store (what the owner routes
//! read); a direct tool call's arguments and result must never appear. alice is the target, bob the delegate, carol another user, dave
//! has no grant.

mod common;

use common::delegated_http::{self as dh};
use common::{grant_role, http_login, spawn_admin_server_tuned};
use kubeclaw_coordinator::llm::direct::direct_task;
use kubeclaw_store::access_grant::{self, Scope};
use kubeclaw_store::agent_run::{self, NewRun, RunStatus, StartedBy, TOOL_CALL_PROFILE};
use kubeclaw_store::registry::{self, API_CHANNEL_INSTANCE};
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

const PW: &str = "correct-horse-battery-22";
const ARGS_MARKER: &str = "CALL-ARGS-MARKER-4410";
const RESULT_MARKER: &str = "CALL-RESULT-MARKER-8802";
const TASK_TEXT: &str = "summarize the quarterly numbers";

struct W {
    addr: std::net::SocketAddr,
    pool: PgPool,
    tokens: std::collections::HashMap<&'static str, String>,
    _guard: kubeclaw_test_support::Guard,
}

async fn add_user(pool: &PgPool, name: &str) -> Uuid {
    use argon2::password_hash::rand_core::OsRng;
    use argon2::password_hash::{PasswordHasher, SaltString};
    let hash = argon2::Argon2::default()
        .hash_password(PW.as_bytes(), &SaltString::generate(&mut OsRng))
        .unwrap()
        .to_string();
    sqlx::query_scalar(r#"INSERT INTO "user" (username, status, password_hash) VALUES ($1, 'active', $2) RETURNING id"#)
        .bind(name)
        .bind(hash)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn world() -> W {
    let (pool, guard) = kubeclaw_test_support::fresh_db().await;
    registry::ensure_api_channel(&pool).await.unwrap();
    let root = add_user(&pool, "root").await;
    grant_role(&pool, "user", &root.to_string(), "admin", "admin:*").await;
    let turns = std::sync::Arc::new(kubeclaw_coordinator::turn::control::TurnControl::default());
    let addr = spawn_admin_server_tuned(pool.clone(), turns, |s| s).await;
    let mut tokens = std::collections::HashMap::new();
    for name in ["alice", "bob", "carol", "dave"] {
        add_user(&pool, name).await;
        tokens.insert(name, http_login(addr, name, PW).await);
    }
    W {
        addr,
        pool,
        tokens,
        _guard: guard,
    }
}

impl W {
    fn t(&self, name: &str) -> &str {
        &self.tokens[name]
    }

    async fn get(&self, who: &str, path: &str) -> (u16, Value) {
        dh::get(self.addr, self.t(who), path).await
    }

    async fn grant(&self, delegate: &str, target: &str, scopes: &[Scope]) -> Uuid {
        dh::grant(&self.pool, delegate, target, scopes, "root").await
    }

    /// A run of `principal` on `instance`, with its own conversation and task; `completed` with `RESULT_MARKER` as the preview.
    async fn run_on(
        &self,
        instance: &str,
        principal: &str,
        profile: &str,
        task_text: &str,
    ) -> Uuid {
        let principal = dh::uid(&self.pool, principal).await;
        let conv: Uuid = sqlx::query_scalar(
            "INSERT INTO conversation (channel_instance_id, conversation_ref, owner_principal) VALUES ($1, $2, $3) RETURNING id",
        )
        .bind(instance)
        .bind(Uuid::new_v4().to_string())
        .bind(principal)
        .fetch_one(&self.pool)
        .await
        .unwrap();
        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO task (id, source, capability, external_id, external_key, principal, channel_instance_id, \
                conversation_ref, conversation_id, origin_turn_id, description, status, deadline_at) \
             VALUES ($1, 'agent', 'general', $2, $2, $3, $4, 'ref', $5, 't1', 'subagent', 'running', now() + interval '1 hour')",
        )
        .bind(id)
        .bind(format!("agent:{id}"))
        .bind(principal)
        .bind(instance)
        .bind(conv)
        .execute(&self.pool)
        .await
        .unwrap();
        let new = NewRun {
            id: Some(id),
            profile: profile.into(),
            mode: "background".into(),
            principal,
            conversation_id: conv,
            channel_instance_id: instance.into(),
            conversation_ref: "ref".into(),
            parent_turn_id: "t1".into(),
            parent_tool_use_id: "tu1".into(),
            task_id: Some(id),
            status: RunStatus::Pending,
            profile_snapshot: json!({"name": profile}),
            effective_tools: json!([]),
            model: None,
            task_text: task_text.into(),
            chain_depth: 0,
            attachments: vec![],
            started_by: StartedBy::Api,
            started_via: None,
            approval_reachable: false,
            run_depth: 0,
            parent_run_id: None,
            api_key: None,
        };
        agent_run::insert(
            &self.pool,
            &new,
            Uuid::new_v4(),
            std::time::Duration::from_secs(60),
            None,
        )
        .await
        .unwrap();
        sqlx::query("UPDATE agent_run SET status = 'completed', ended_at = now(), result_preview = $2 WHERE id = $1")
            .bind(id)
            .bind(RESULT_MARKER)
            .execute(&self.pool)
            .await
            .unwrap();
        id
    }

    async fn agent_run(&self, owner: &str) -> Uuid {
        self.run_on(API_CHANNEL_INSTANCE, owner, "general", TASK_TEXT)
            .await
    }

    async fn tool_call(&self, owner: &str) -> Uuid {
        self.run_on(
            API_CHANNEL_INSTANCE,
            owner,
            TOOL_CALL_PROFILE,
            &direct_task("http_get", &json!({"path": ARGS_MARKER})),
        )
        .await
    }
}

fn items(v: &Value) -> Vec<Value> {
    v["items"].as_array().unwrap().clone()
}

fn ids(v: &Value) -> Vec<String> {
    let mut out: Vec<String> = items(v)
        .iter()
        .map(|i| i["id"].as_str().unwrap().to_string())
        .collect();
    out.sort();
    out
}

fn sorted(id: &[Uuid]) -> Vec<String> {
    let mut out: Vec<String> = id.iter().map(|i| i.to_string()).collect();
    out.sort();
    out
}

fn assert_call_is_withheld(v: &Value) {
    let text = v.to_string();
    assert!(
        !text.contains(ARGS_MARKER) && !text.contains(RESULT_MARKER),
        "{text}"
    );
    for absent in [
        "arguments",
        "result",
        "is_error",
        "truncated",
        "pending_approval_id",
        "task",
    ] {
        assert!(v.get(absent).is_none(), "{absent}: {text}");
    }
}

#[tokio::test]
async fn a_delegate_lists_both_kinds_with_kind_and_label_and_a_tool_call_withholds_arguments_and_result(
) {
    let w = world().await;
    w.grant("bob", "alice", &[Scope::RunsRead]).await;
    let (run, call) = (w.agent_run("alice").await, w.tool_call("alice").await);
    w.agent_run("carol").await;

    let (status, list) = w.get("bob", "/v1/delegated/runs").await;
    assert_eq!(status, 200, "{list}");
    assert_eq!(ids(&list), sorted(&[run, call]));
    for item in items(&list) {
        assert_eq!(item["user"]["username"], "alice");
        assert!(item["user"]["id"].is_string() && item["user"]["integration"] == false);
        let tool_call = item["id"] == call.to_string();
        assert_eq!(
            item["kind"],
            if tool_call { "tool_call" } else { "agent_run" }
        );
        assert!(item.get("task").is_none(), "{item}");
        if tool_call {
            assert_eq!(
                (item["tool"].as_str(), item["status"].as_str()),
                (Some("http_get"), Some("completed"))
            );
            assert_call_is_withheld(&item);
        } else {
            assert_eq!(item["profile"], "general");
        }
    }
    let (_, named) = w.get("bob", "/v1/delegated/runs?user=alice").await;
    assert_eq!(ids(&named), sorted(&[run, call]));
    // Both kinds are one collection; each item says whether the run has ended (`terminal`) and its instants are in the one format.
    for item in items(&list).iter().chain(items(&named).iter()) {
        assert_eq!(
            item["terminal"],
            json!(true),
            "the seeded runs are completed: {item}"
        );
        let t = item["created_at"].as_str().unwrap();
        assert!(t.len() == 24 && t.ends_with('Z'), "{t}");
    }

    let (status, one) = w.get("bob", &format!("/v1/delegated/runs/{call}")).await;
    assert_eq!(status, 200, "{one}");
    assert_eq!(
        (
            one["kind"].as_str(),
            one["tool"].as_str(),
            one["user"]["username"].as_str()
        ),
        (Some("tool_call"), Some("http_get"), Some("alice"))
    );
    assert_call_is_withheld(&one);

    // An agent run's full view is the owner's view: task text and result preview (D6).
    let (status, full) = w.get("bob", &format!("/v1/delegated/runs/{run}")).await;
    assert_eq!(status, 200, "{full}");
    assert_eq!(
        (
            full["kind"].as_str(),
            full["task"].as_str(),
            full["result"].as_str()
        ),
        (Some("agent_run"), Some(TASK_TEXT), Some(RESULT_MARKER))
    );
    assert_eq!(full["user"]["username"], "alice");
}

#[tokio::test]
async fn without_an_active_covering_grant_everything_is_the_missing_id_404() {
    let w = world().await;
    let (run, call) = (w.agent_run("alice").await, w.tool_call("alice").await);
    w.grant(
        "bob",
        "alice",
        &[Scope::Activity, Scope::ApprovalsRead, Scope::UsageRead],
    )
    .await; // wrong scope
    w.grant("carol", "bob", &[Scope::RunsRead]).await; // another target
    let reference = w
        .get("dave", &format!("/v1/delegated/runs/{}", Uuid::new_v4()))
        .await;
    assert_eq!(reference.0, 404);
    for (who, user) in [
        ("bob", "wrong scope"),
        ("carol", "other target"),
        ("dave", "no grant"),
    ] {
        for id in [run, call] {
            assert_eq!(
                w.get(who, &format!("/v1/delegated/runs/{id}")).await,
                reference,
                "{user}"
            );
        }
        let (status, list) = w.get(who, "/v1/delegated/runs").await;
        assert_eq!((status, items(&list).len()), (200, 0), "{user}");
        let (status, body) = w.get(who, "/v1/delegated/runs?user=alice").await;
        assert_eq!(
            (status, body["code"].as_str(), body["field"].as_str()),
            (404, Some("not_found"), Some("user")),
            "{user}"
        );
    }
    assert_eq!(
        w.get("dave", "/v1/delegated/runs/not-a-uuid").await,
        reference,
        "a malformed id is the same 404"
    );
    assert_eq!(
        w.get("dave", "/v1/delegated/runs?user=nobody").await,
        w.get("dave", "/v1/delegated/runs?user=alice").await
    );
    // The twin: a covering grant reads the same ids.
    w.grant("dave", "alice", &[Scope::RunsRead]).await;
    assert_eq!(
        w.get("dave", &format!("/v1/delegated/runs/{run}")).await.0,
        200
    );
}

#[tokio::test]
async fn expired_revoked_and_integration_delegates_read_nothing() {
    let w = world().await;
    let (run, call) = (w.agent_run("alice").await, w.tool_call("alice").await);
    let missing = w
        .get("bob", &format!("/v1/delegated/runs/{}", Uuid::new_v4()))
        .await;
    let path = format!("/v1/delegated/runs/{call}");
    let g = w.grant("bob", "alice", &[Scope::RunsRead]).await;
    assert_eq!(w.get("bob", &path).await.0, 200);
    dh::expire(&w.pool, g).await;
    assert_eq!(w.get("bob", &path).await, missing, "expired");
    assert!(items(&w.get("bob", "/v1/delegated/runs").await.1).is_empty());
    let g = w.grant("bob", "alice", &[Scope::RunsRead]).await;
    assert_eq!(w.get("bob", &path).await.0, 200);
    dh::revoke(&w.pool, g, "root").await;
    assert_eq!(w.get("bob", &path).await, missing, "revoked");
    w.grant("bob", "alice", &[Scope::RunsRead]).await;
    assert_eq!(
        w.get("bob", &format!("/v1/delegated/runs/{run}")).await.0,
        200
    );
    assert!(
        access_grant::set_integration(&w.pool, dh::uid(&w.pool, "bob").await, true)
            .await
            .unwrap()
    );
    assert_eq!(
        w.get("bob", &path).await,
        missing,
        "delegate flagged integration"
    );
}

#[tokio::test]
async fn an_api_key_is_session_required_on_both_routes() {
    let w = world().await;
    w.grant("bob", "alice", &[Scope::RunsRead]).await;
    let call = w.tool_call("alice").await;
    let key = dh::api_key(w.addr, w.t("bob"), "bob").await;
    for path in [
        "/v1/delegated/runs".to_string(),
        format!("/v1/delegated/runs/{call}"),
    ] {
        let (status, body) = dh::get(w.addr, &key, &path).await;
        assert_eq!(
            (status, body["code"].as_str()),
            (403, Some("session_required")),
            "{path}"
        );
        assert_eq!(w.get("bob", &path).await.0, 200, "twin: the session");
    }
}

#[tokio::test]
async fn only_api_channel_runs_of_the_visible_targets_appear_and_a_delegates_own_do_not() {
    let w = world().await;
    w.grant("bob", "alice", &[Scope::RunsRead]).await;
    let hers = w.agent_run("alice").await;
    w.agent_run("bob").await; // the delegate's own run: no self view
    w.tool_call("bob").await;
    common::insert_channel(&w.pool, "chat-1").await;
    w.run_on("chat-1", "alice", "general", TASK_TEXT).await; // not on the API channel: the owner routes do not show it either
    let (_, list) = w.get("bob", "/v1/delegated/runs").await;
    assert_eq!(ids(&list), sorted(&[hers]));
    // The owner routes are unchanged: bob sees his own two runs there, and not alice's.
    assert_eq!(items(&w.get("bob", "/v1/agent-runs").await.1).len(), 1);
    assert_eq!(items(&w.get("bob", "/v1/tool-calls").await.1).len(), 1);
    assert_eq!(w.get("bob", &format!("/v1/agent-runs/{hers}")).await.0, 404);
    let (status, own) = w.get("alice", &format!("/v1/agent-runs/{hers}")).await;
    assert_eq!((status, own["task"].as_str()), (200, Some(TASK_TEXT)));
}

#[tokio::test]
async fn the_list_pages_newest_first_and_the_owner_view_of_a_tool_call_keeps_its_arguments() {
    let w = world().await;
    w.grant("bob", "alice", &[Scope::RunsRead]).await;
    let mut all = Vec::new();
    for i in 0..3 {
        all.push(if i % 2 == 0 {
            w.agent_run("alice").await
        } else {
            w.tool_call("alice").await
        });
    }
    let (_, first) = w.get("bob", "/v1/delegated/runs?limit=2").await;
    assert_eq!(items(&first).len(), 2);
    let cursor = first["next_cursor"].as_str().unwrap();
    let (_, second) = w
        .get(
            "bob",
            &format!("/v1/delegated/runs?limit=2&cursor={cursor}"),
        )
        .await;
    assert_eq!(items(&second).len(), 1);
    let mut seen: Vec<String> = items(&first)
        .iter()
        .chain(items(&second).iter())
        .map(|i| i["id"].as_str().unwrap().to_string())
        .collect();
    let newest_first: Vec<String> = all.iter().rev().map(|i| i.to_string()).collect();
    assert_eq!(seen, newest_first);
    seen.sort();
    assert_eq!(seen, sorted(&all));
    // The owner's own tool-call view still carries the arguments (the delegated view is the one that withholds).
    let (status, own) = w.get("alice", &format!("/v1/tool-calls/{}", all[1])).await;
    assert_eq!(
        (status, own["arguments"]["path"].as_str()),
        (200, Some(ARGS_MARKER))
    );
    let (status, bad) = w.get("bob", "/v1/delegated/runs?wait=5").await;
    assert_eq!(
        (status, bad["code"].as_str(), bad["field"].as_str()),
        (400, Some("unknown_parameter"), Some("wait")),
        "unknown query parameters are refused, naming the parameter"
    );
}

#[tokio::test]
async fn a_waiting_agent_run_shows_no_pending_approval_id_on_list_or_get() {
    let w = world().await;
    w.grant("bob", "alice", &[Scope::RunsRead]).await;
    let (run, approval) = dh::park_run_rows(&w.pool, "alice", ARGS_MARKER).await;

    // The twin: the owner's own view names the approval the run is parked on.
    let (status, own) = w.get("alice", &format!("/v1/agent-runs/{run}")).await;
    assert_eq!(status, 200, "{own}");
    assert_eq!(
        (own["status"].as_str(), own["pending_approval_id"].as_str()),
        (Some("waiting"), Some(approval.to_string().as_str()))
    );

    let (status, list) = w.get("bob", "/v1/delegated/runs").await;
    assert_eq!(status, 200, "{list}");
    let listed = items(&list);
    assert_eq!(ids(&list), sorted(&[run]));
    assert_eq!(listed[0]["status"], "waiting");
    let (status, one) = w.get("bob", &format!("/v1/delegated/runs/{run}")).await;
    assert_eq!(status, 200, "{one}");
    assert_eq!(
        (one["status"].as_str(), one["kind"].as_str()),
        (Some("waiting"), Some("agent_run"))
    );
    for (what, v) in [("list", &listed[0]), ("get", &one)] {
        assert!(v.get("pending_approval_id").is_none(), "{what}: {v}");
        let text = v.to_string();
        assert!(
            !text.contains(&approval.to_string()) && !text.contains(ARGS_MARKER),
            "{what}: {text}"
        );
    }
}

/// After the parked request is decided, the owner's view names it in `last_approval`; the delegate's list and get never carry the key.
#[tokio::test]
async fn a_decided_approval_is_the_owners_last_approval_and_never_the_delegates() {
    let w = world().await;
    w.grant("bob", "alice", &[Scope::RunsRead]).await;
    let (run, approval) = dh::park_run_rows(&w.pool, "alice", ARGS_MARKER).await;
    sqlx::query(
        "UPDATE approval_request SET state = 'denied', resolution = 'api', decided_at = now(), channel_code_hash = NULL, \
         owner_subject = NULL WHERE id = $1",
    )
    .bind(approval)
    .execute(&w.pool)
    .await
    .unwrap();
    sqlx::query("UPDATE agent_run SET status = 'completed', ended_at = now(), parked_call = NULL WHERE id = $1")
        .bind(run)
        .execute(&w.pool)
        .await
        .unwrap();

    // The twin: the owner sees how the request ended.
    let (status, own) = w.get("alice", &format!("/v1/agent-runs/{run}")).await;
    assert_eq!(status, 200, "{own}");
    assert_eq!(
        (
            own["last_approval"]["id"].as_str(),
            own["last_approval"]["outcome"].as_str()
        ),
        (Some(approval.to_string().as_str()), Some("denied")),
        "{own}"
    );

    let (status, list) = w.get("bob", "/v1/delegated/runs").await;
    assert_eq!(status, 200, "{list}");
    let (status, one) = w.get("bob", &format!("/v1/delegated/runs/{run}")).await;
    assert_eq!(status, 200, "{one}");
    for (what, v) in [("list", &items(&list)[0]), ("get", &one)] {
        assert!(v.get("last_approval").is_none(), "{what}: {v}");
        assert!(
            !v.to_string().contains(&approval.to_string()),
            "{what}: {v}"
        );
    }
}
