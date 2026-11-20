//! The user approvals API (docs/specs/2026-11-20-v2-structured-approvals.md sections 4.5 and 4.7): `/v1/approvals*` on
//! the admin listener, driven against real gated turns. The admin server shares the turn's `TurnControl`, so the API sees the
//! same registry the gate registers into.

mod common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{done, grant_both, grant_role, insert_channel, insert_user, result_text, rich_deps, turn_ctx};
use kubeclaw_coordinator::admin::AdminState;
use kubeclaw_coordinator::llm::{FakeLlm, StreamEvent};
use kubeclaw_coordinator::turn::approval::{canonical_args, DEFAULT_APPROVAL_MAX_ARGS_BYTES};
use kubeclaw_coordinator::turn::approval_row::{set_test_resolve_delay, set_test_resolve_panic};
use kubeclaw_coordinator::turn::control::{Admission, Canceller, Entered, Owner, SlotKey, TurnControl};
use kubeclaw_coordinator::turn::{OutboundRich, TurnKind};
use kubeclaw_coordinator::{run_turn, CallResult, FakeCapability, McpTool, OutboundSink, RouteOutcome, TurnDeps};
use kubeclaw_proto::channel::{ApprovalRequest, ApprovalResolved};
use kubeclaw_store::approval_request::{self as ar, NewApproval};
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

const HANG: Duration = Duration::from_secs(30);
const CHAN: &str = "chan-1";
const NATIVE: &str = "alice-native";
const PASSWORD: &str = "correct horse battery";

/// A sink for a session that declared `Features.approvals`: frames are recorded, text prompts never arrive.
#[derive(Default)]
struct Sink {
    requests: Mutex<Vec<ApprovalRequest>>,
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
    async fn send_end(&self, _t: &str, _text: &str, _e: Option<String>, _r: OutboundRich) -> anyhow::Result<RouteOutcome> {
        Ok(RouteOutcome::Delivered)
    }
    async fn send_ephemeral_reply(&self, _running: &str, _fresh: &str, _conv: &str, _text: &str) -> RouteOutcome {
        RouteOutcome::Delivered
    }
    fn approvals_enabled(&self, _running: &str) -> bool {
        true
    }
    async fn send_approval_request(&self, _running: &str, _fresh: &str, msg: ApprovalRequest) -> RouteOutcome {
        self.requests.lock().unwrap().push(msg);
        RouteOutcome::Delivered
    }
    async fn send_approval_resolved(&self, _running: &str, _msg: ApprovalResolved) {}
}

struct W {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    alice: PrincipalId,
    sink: Arc<Sink>,
    cap: Arc<FakeCapability>,
    llm: Arc<FakeLlm>,
    deps: Arc<TurnDeps>,
    addr: std::net::SocketAddr,
    http: reqwest::Client,
    /// Alice's session token.
    token: String,
}

fn send_args() -> Value {
    json!({"to": "a", "body": "é"})
}

fn call(id: &str) -> StreamEvent {
    StreamEvent::ToolCall { id: id.into(), name: "mail__send".into(), arguments: send_args() }
}

fn batch(id: &str) -> Vec<StreamEvent> {
    vec![call(id), StreamEvent::End { stop_reason: "tool_use".into() }]
}

async fn seed_password(pool: &PgPool, user: PrincipalId) {
    use argon2::password_hash::rand_core::OsRng;
    use argon2::password_hash::{PasswordHasher, SaltString};
    let salt = SaltString::generate(&mut OsRng);
    let hash = argon2::Argon2::default().hash_password(PASSWORD.as_bytes(), &salt).unwrap().to_string();
    sqlx::query(r#"UPDATE "user" SET password_hash = $1 WHERE id = $2"#)
        .bind(hash)
        .bind(user.0)
        .execute(pool)
        .await
        .unwrap();
}

/// alice on `chan-1` with capability `mail` whose `send` is approval-gated; the admin API served over the turns' own
/// `TurnControl`.
async fn world_with(
    script: Vec<Vec<StreamEvent>>,
    timeout: Duration,
    tune: impl FnOnce(AdminState) -> AdminState,
) -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice").await;
    seed_password(&pool, alice).await;
    insert_channel(&pool, CHAN).await;
    common::seed_capability(&pool, "mail", "http://mail.test/mcp", &[]).await;
    sqlx::query("UPDATE capability_manifest SET approval_tools = '[\"send\"]'::jsonb WHERE name = 'mail'")
        .execute(&pool)
        .await
        .unwrap();
    grant_both(&pool, &alice, CHAN, "capability:mail").await;
    let mut results = HashMap::new();
    results.insert(
        "send".to_string(),
        CallResult { content: json!([{"type": "text", "text": "mail-sent"}]), is_error: false },
    );
    let send = McpTool {
        name: "send".into(),
        description: "d".into(),
        input_schema: json!({"type": "object", "required": ["to"], "properties": {"to": {"type": "string"}}}),
    };
    let cap = Arc::new(FakeCapability::new(vec![send], results));
    let sink = Arc::new(Sink::default());
    let llm = Arc::new(FakeLlm::scripted(script));
    let mut d = rich_deps(pool.clone(), llm.clone(), cap.clone(), sink.clone());
    let turns = Arc::new(
        TurnControl::default()
            .with_approval_timeout(timeout)
            .with_approval_max_args_bytes(DEFAULT_APPROVAL_MAX_ARGS_BYTES),
    );
    d.turn_control = turns.clone();
    let addr = common::spawn_admin_server_tuned(pool.clone(), turns, tune).await;
    let token = common::http_login(addr, "alice", PASSWORD).await;
    W { pool, _g: g, alice, sink, cap, llm, deps: Arc::new(d), addr, http: reqwest::Client::new(), token }
}

async fn world(script: Vec<Vec<StreamEvent>>) -> W {
    world_with(script, Duration::from_secs(60), |s| s).await
}

fn key(conv: &str) -> SlotKey {
    SlotKey::new(CHAN, conv)
}

struct Running {
    handle: tokio::task::JoinHandle<anyhow::Result<RouteOutcome>>,
    conv: String,
}

/// Admits and spawns one inbound turn in conversation `conv`.
async fn spawn_turn(w: &W, conv: &str) -> Running {
    let mut ctx = turn_ctx(&w.pool, w.alice, CHAN, conv).await;
    ctx.kind = TurnKind::Inbound;
    ctx.native_identity = Some(NATIVE.to_string());
    let slot = match w.deps.turn_control.enter(
        key(conv),
        Admission { turn_id: ctx.turn_id.0.clone(), owner: Owner::new(w.alice, NATIVE), idempotency_key: None },
    ) {
        Entered::Running(g) => g,
        _ => panic!("the conversation was expected to be idle"),
    };
    let deps = w.deps.clone();
    let handle = tokio::spawn(async move {
        let _slot = slot;
        run_turn(&deps, ctx, Some("go".into()), Vec::new()).await
    });
    Running { handle, conv: conv.to_string() }
}

async fn finish(w: &W, r: Running) {
    tokio::time::timeout(HANG, r.handle).await.expect("turn hung").unwrap().expect("run_turn");
    assert!(!w.deps.turn_control.approvals().pending(&key(&r.conv)), "no pending approval may outlive its turn");
}

/// A pending approval of `w`'s next turn: `(turn, id, arguments_sha256)`, once published to the API.
async fn start(w: &W, conv: &str) -> (Running, Uuid, String) {
    let n = w.sink.requests.lock().unwrap().len();
    let r = spawn_turn(w, conv).await;
    let req = tokio::time::timeout(HANG, async {
        loop {
            if let Some(r) = w.sink.requests.lock().unwrap().get(n) {
                return r.clone();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("approval frame never arrived");
    let approval = req.approval.unwrap();
    let id = Uuid::parse_str(&approval.id).unwrap();
    tokio::time::timeout(HANG, async {
        while w.deps.turn_control.approvals().get(id).is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the approval was never published");
    (r, id, approval.arguments_sha256)
}

fn url(w: &W, path: &str) -> String {
    format!("http://{}{}", w.addr, path)
}

async fn get_as(w: &W, bearer: &str, path: &str) -> (u16, Value) {
    let r = w.http.get(url(w, path)).bearer_auth(bearer).send().await.unwrap();
    (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
}

async fn get(w: &W, path: &str) -> (u16, Value) {
    get_as(w, &w.token, path).await
}

async fn decide_as(w: &W, bearer: &str, id: impl std::fmt::Display, decision: &str, sha: &str) -> (u16, Value) {
    let r = w
        .http
        .post(url(w, &format!("/v1/approvals/{id}/decision")))
        .bearer_auth(bearer)
        .json(&json!({"decision": decision, "arguments_sha256": sha}))
        .send()
        .await
        .unwrap();
    (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
}

async fn decide(w: &W, id: Uuid, decision: &str, sha: &str) -> (u16, Value) {
    decide_as(w, &w.token, id, decision, sha).await
}

fn sends(w: &W) -> usize {
    w.cap.calls().iter().filter(|(_, _, t)| t == "send").count()
}

async fn rows(pool: &PgPool) -> Vec<(String, Option<String>)> {
    sqlx::query_as("SELECT state, resolution FROM approval_request ORDER BY created_at")
        .fetch_all(pool)
        .await
        .unwrap()
}

async fn audit(pool: &PgPool) -> Vec<(String, Option<String>)> {
    sqlx::query_as("SELECT reason, via FROM authz_audit WHERE resource LIKE 'approval:%' ORDER BY id")
        .fetch_all(pool)
        .await
        .unwrap()
}

/// Waits (bounded) until the first stored approval has left `pending`.
async fn settled_rows(pool: &PgPool) -> Vec<(String, Option<String>)> {
    tokio::time::timeout(HANG, async {
        loop {
            let r = rows(pool).await;
            if !r.is_empty() && r.iter().all(|(s, _)| s != "pending") {
                return r;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the approval row stayed pending")
}

/// Creates an API key for alice through her session; `(id, plaintext)`.
async fn mint_key(w: &W, name: &str, approvals: bool) -> (String, String) {
    let r = w
        .http
        .post(url(w, "/admin/users/alice/api-keys"))
        .bearer_auth(&w.token)
        .json(&json!({"name": name, "approvals": approvals}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);
    let v: Value = r.json().await.unwrap();
    assert_eq!(v["approvals"], approvals);
    (v["id"].as_str().unwrap().into(), v["key"].as_str().unwrap().into())
}

#[tokio::test]
async fn session_lists_gets_and_approves_own_pending_approval() {
    let w = world(vec![batch("c1"), done()]).await;
    let (r, id, sha) = start(&w, "c1").await;
    let (status, list) = get(&w, "/v1/approvals?state=pending").await;
    assert_eq!(status, 200);
    assert_eq!(list["items"].as_array().unwrap().len(), 1);
    assert_eq!(list["items"][0]["id"], id.to_string());
    assert_eq!(list["items"][0]["state"], "pending");
    assert_eq!(list["items"][0]["tool"], "mail__send");
    assert!(list["items"][0].get("arguments").is_none(), "lists never carry arguments");
    assert!(list["next_cursor"].is_null());
    let (status, one) = get(&w, &format!("/v1/approvals/{id}")).await;
    assert_eq!((status, one["id"].as_str()), (200, Some(id.to_string().as_str())));
    assert_eq!(one["arguments_sha256"], sha);

    let (status, done_view) = decide(&w, id, "approve", &sha).await;
    assert_eq!(status, 200, "{done_view}");
    assert_eq!((done_view["state"].as_str(), done_view["resolution"].as_str()), (Some("approved"), Some("api")));
    assert!(done_view["decided_at"].is_string());
    finish(&w, r).await;
    assert_eq!(sends(&w), 1, "the tool ran");
    assert_eq!(audit(&w.pool).await, vec![("approved".to_string(), Some("api".to_string()))]);
    assert_eq!(rows(&w.pool).await, vec![("approved".to_string(), Some("api".to_string()))]);
    // The table list now shows it resolved; pending is empty.
    let (_, all) = get(&w, "/v1/approvals").await;
    assert_eq!(all["items"][0]["state"], "approved");
    let (_, pending) = get(&w, "/v1/approvals?state=pending").await;
    assert!(pending["items"].as_array().unwrap().is_empty());
    let (status, bad) = get(&w, "/v1/approvals?state=bogus").await;
    assert_eq!((status, bad["code"].as_str()), (400, Some("invalid_state")));
}

#[tokio::test]
async fn deny_returns_denied_and_the_model_sees_declined() {
    let w = world(vec![batch("c1"), done()]).await;
    let (r, id, sha) = start(&w, "c1").await;
    let (status, v) = decide(&w, id, "deny", &sha).await;
    assert_eq!((status, v["state"].as_str(), v["resolution"].as_str()), (200, Some("denied"), Some("api")));
    finish(&w, r).await;
    assert_eq!(sends(&w), 0);
    assert_eq!(result_text(&w.llm.requests()[1], "c1"), "The user declined this tool call.");
    assert_eq!(audit(&w.pool).await, vec![("declined".to_string(), Some("api".to_string()))]);
}

#[tokio::test]
async fn invalid_decision_is_a_400() {
    let w = world(vec![batch("c1"), done()]).await;
    let (r, id, sha) = start(&w, "c1").await;
    let (status, v) = decide(&w, id, "maybe", &sha).await;
    assert_eq!((status, v["code"].as_str(), v["field"].as_str()), (400, Some("invalid_decision"), Some("decision")));
    let (status, _) = decide(&w, id, "deny", &sha).await;
    assert_eq!(status, 200);
    finish(&w, r).await;
}

#[tokio::test]
async fn arguments_present_only_on_pending_get() {
    let w = world(vec![batch("c1"), done()]).await;
    let (r, id, sha) = start(&w, "c1").await;
    let (_, pending) = get(&w, &format!("/v1/approvals/{id}")).await;
    assert_eq!(pending["arguments"], send_args());
    assert_eq!(
        serde_json::to_string(&pending["arguments"]).unwrap(),
        canonical_args(&send_args()),
        "the digested bytes are the arguments' canonical form"
    );
    assert_eq!(decide(&w, id, "approve", &sha).await.0, 200);
    finish(&w, r).await;
    let (status, resolved) = get(&w, &format!("/v1/approvals/{id}")).await;
    assert_eq!(status, 200);
    assert_eq!(resolved["state"], "approved");
    assert!(resolved.get("arguments").is_none(), "a resolved object carries no arguments");
    let (_, all) = get(&w, "/v1/approvals").await;
    assert!(all["items"][0].get("arguments").is_none());
}

#[tokio::test]
async fn foreign_and_missing_ids_are_indistinguishable() {
    let w = world(vec![batch("c1"), done()]).await;
    let bob = insert_user(&w.pool, "bob").await;
    seed_password(&w.pool, bob).await;
    let bob_token = common::http_login(w.addr, "bob", PASSWORD).await;
    let (r, id, sha) = start(&w, "c1").await;
    let missing = Uuid::new_v4();

    let foreign_get = get_as(&w, &bob_token, &format!("/v1/approvals/{id}")).await;
    let missing_get = get_as(&w, &bob_token, &format!("/v1/approvals/{missing}")).await;
    assert_eq!(foreign_get.0, 404);
    assert_eq!(foreign_get, missing_get);
    let foreign_post = decide_as(&w, &bob_token, id, "approve", &sha).await;
    let missing_post = decide_as(&w, &bob_token, missing, "approve", &sha).await;
    assert_eq!(foreign_post.0, 404);
    assert_eq!(foreign_post, missing_post);
    assert_eq!(foreign_post.1["code"], "not_found");
    let (_, bobs) = get_as(&w, &bob_token, "/v1/approvals").await;
    assert!(bobs["items"].as_array().unwrap().is_empty());
    let (_, bobs_pending) = get_as(&w, &bob_token, "/v1/approvals?state=pending").await;
    assert!(bobs_pending["items"].as_array().unwrap().is_empty());

    // The same holds once the approval is resolved and only the stored row remains.
    assert_eq!(decide(&w, id, "approve", &sha).await.0, 200);
    finish(&w, r).await;
    let foreign_get = get_as(&w, &bob_token, &format!("/v1/approvals/{id}")).await;
    assert_eq!(foreign_get, get_as(&w, &bob_token, &format!("/v1/approvals/{missing}")).await);
    let foreign_post = decide_as(&w, &bob_token, id, "approve", &sha).await;
    assert_eq!(foreign_post, decide_as(&w, &bob_token, missing, "approve", &sha).await);
    assert_eq!(foreign_post.0, 404);
}

#[tokio::test]
async fn wrong_digest_is_409_arguments_mismatch_and_stays_pending() {
    let w = world(vec![batch("c1"), done()]).await;
    let (r, id, sha) = start(&w, "c1").await;
    let (status, v) = decide(&w, id, "approve", &"0".repeat(64)).await;
    assert_eq!((status, v["code"].as_str()), (409, Some("arguments_mismatch")));
    let (_, still) = get(&w, &format!("/v1/approvals/{id}")).await;
    assert_eq!(still["state"], "pending");
    assert_eq!(sends(&w), 0);
    assert_eq!(decide(&w, id, "approve", &sha).await.0, 200);
    finish(&w, r).await;
    assert_eq!(sends(&w), 1);
}

#[tokio::test]
async fn expired_or_resolved_is_409_not_pending_with_state() {
    let w = world_with(vec![batch("c1"), done()], Duration::from_secs(1), |s| s).await;
    let (r, id, sha) = start(&w, "c1").await;
    finish(&w, r).await;
    let (status, v) = decide(&w, id, "approve", &sha).await;
    assert_eq!((status, v["code"].as_str(), v["state"].as_str()), (409, Some("not_pending"), Some("expired")));
    assert_eq!(settled_rows(&w.pool).await, vec![("expired".to_string(), Some("timeout".to_string()))]);

    let w = world(vec![batch("c1"), done()]).await;
    let (r, id, sha) = start(&w, "c1").await;
    assert_eq!(decide(&w, id, "deny", &sha).await.0, 200);
    finish(&w, r).await;
    let (status, v) = decide(&w, id, "approve", &sha).await;
    assert_eq!((status, v["code"].as_str(), v["state"].as_str()), (409, Some("not_pending"), Some("denied")));
}

#[tokio::test]
async fn cancelled_turn_answers_409_not_pending_cancelled() {
    // The turn is cancelled while the approval waits: the entry is gone and the stored row says cancelled.
    let w = world(vec![batch("c1"), done()]).await;
    let (r, id, sha) = start(&w, "c1").await;
    let report = w.deps.turn_control.cancel_for_owner(&key("c1"), &Owner::new(w.alice, NATIVE), Canceller::Principal(w.alice));
    assert!(report.running);
    finish(&w, r).await;
    settled_rows(&w.pool).await;
    let (status, v) = decide(&w, id, "approve", &sha).await;
    assert_eq!((status, v["code"].as_str(), v["state"].as_str()), (409, Some("not_pending"), Some("cancelled")));
    assert_eq!(sends(&w), 0);

    // The decision is delivered, then the row task dies before it answers: the dropped acknowledgement is a cancel.
    let w = world(vec![batch("c1"), done()]).await;
    let (r, id, sha) = start(&w, "c1").await;
    set_test_resolve_panic(Some(id));
    let (status, v) = decide(&w, id, "approve", &sha).await;
    set_test_resolve_panic(None);
    assert_eq!((status, v["code"].as_str(), v["state"].as_str()), (409, Some("not_pending"), Some("cancelled")));
    finish(&w, r).await;
    assert_eq!(sends(&w), 0, "an approval that did not commit never runs the tool");
    assert_eq!(settled_rows(&w.pool).await, vec![("cancelled".to_string(), Some("record_failed".to_string()))]);
}

#[tokio::test]
async fn slow_ack_returns_202_pending() {
    let w = world_with(vec![batch("c1"), done()], Duration::from_secs(60), |s| s.with_approval_ack_wait(Duration::from_millis(300))).await;
    let (r, id, sha) = start(&w, "c1").await;
    set_test_resolve_delay(Some((id, Duration::from_millis(2000))));
    let (status, v) = decide(&w, id, "approve", &sha).await;
    set_test_resolve_delay(None);
    assert_eq!(status, 202, "{v}");
    assert_eq!((v["id"].as_str(), v["state"].as_str()), (Some(id.to_string().as_str()), Some("pending")));
    assert!(v.get("arguments").is_none());
    // The decision still lands.
    finish(&w, r).await;
    assert_eq!(settled_rows(&w.pool).await, vec![("approved".to_string(), Some("api".to_string()))]);
    assert_eq!(sends(&w), 1);
}

#[tokio::test]
async fn ordinary_api_key_is_refused() {
    let w = world(vec![batch("c1"), done()]).await;
    let (r, id, sha) = start(&w, "c1").await;
    let (_, ordinary) = mint_key(&w, "plain", false).await;
    for (path, status_code) in [("/v1/approvals", 403), (&format!("/v1/approvals/{id}") as &str, 403), ("/v1/approvals/events", 403)] {
        let (status, v) = get_as(&w, &ordinary, path).await;
        assert_eq!((status, v["code"].as_str()), (status_code, Some("approvals_key_required")), "{path}");
    }
    let (status, v) = decide_as(&w, &ordinary, id, "approve", &sha).await;
    assert_eq!((status, v["code"].as_str()), (403, Some("approvals_key_required")));
    assert_eq!(sends(&w), 0);
    assert_eq!(decide(&w, id, "deny", &sha).await.0, 200);
    finish(&w, r).await;
}

#[tokio::test]
async fn approvals_key_is_accepted() {
    let w = world(vec![batch("c1"), done()]).await;
    let (r, id, sha) = start(&w, "c1").await;
    let (key_id, approvals_key) = mint_key(&w, "ci", true).await;
    mint_key(&w, "plain", false).await;
    let (status, list) = get_as(&w, &approvals_key, "/v1/approvals?state=pending").await;
    assert_eq!((status, list["items"][0]["id"].as_str()), (200, Some(id.to_string().as_str())));
    let (status, v) = decide_as(&w, &approvals_key, id, "approve", &sha).await;
    assert_eq!((status, v["state"].as_str()), (200, Some("approved")));
    finish(&w, r).await;
    // The key listing and get show the flag.
    let (_, keys) = get(&w, "/admin/users/alice/api-keys").await;
    let flags: HashMap<String, bool> =
        keys["items"].as_array().unwrap().iter().map(|k| (k["name"].as_str().unwrap().into(), k["approvals"].as_bool().unwrap())).collect();
    assert_eq!(flags, HashMap::from([("ci".to_string(), true), ("plain".to_string(), false)]));
    let (_, one) = get(&w, &format!("/admin/users/alice/api-keys/{key_id}")).await;
    assert_eq!(one["approvals"], true);
}

#[tokio::test]
async fn api_key_cannot_mint_an_approvals_key() {
    let w = world(vec![]).await;
    let (_, approvals_key) = mint_key(&w, "ci", true).await;
    let r = w
        .http
        .post(url(&w, "/admin/users/alice/api-keys"))
        .bearer_auth(&approvals_key)
        .json(&json!({"name": "successor", "approvals": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
    assert_eq!(r.json::<Value>().await.unwrap()["code"], "api_key_cannot_mint");
    let (_, ordinary) = mint_key(&w, "plain", false).await;
    let r = w
        .http
        .post(url(&w, "/admin/users/alice/api-keys"))
        .bearer_auth(&ordinary)
        .json(&json!({"name": "successor", "approvals": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.json::<Value>().await.unwrap()["code"], "api_key_cannot_mint");
}

#[tokio::test]
async fn approvals_flag_is_self_only() {
    let w = world(vec![]).await;
    let admin = insert_user(&w.pool, "root").await;
    seed_password(&w.pool, admin).await;
    grant_role(&w.pool, "user", &admin.0.to_string(), "admin", "admin:*").await;
    let admin_token = common::http_login(w.addr, "root", PASSWORD).await;
    let r = w
        .http
        .post(url(&w, "/admin/users/alice/api-keys"))
        .bearer_auth(&admin_token)
        .json(&json!({"name": "for-alice", "approvals": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
    assert_eq!(r.json::<Value>().await.unwrap()["code"], "approvals_key_self_only");
    // Without the flag the admin may still issue the key (the existing rule), and it does not carry the flag.
    let r = w
        .http
        .post(url(&w, "/admin/users/alice/api-keys"))
        .bearer_auth(&admin_token)
        .json(&json!({"name": "for-alice"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);
    assert_eq!(r.json::<Value>().await.unwrap()["approvals"], false);
}

/// Reads server-sent events off a response body, one frame (the text before a blank line) at a time.
struct Sse {
    resp: reqwest::Response,
    buf: String,
}

impl Sse {
    async fn open(w: &W, bearer: &str) -> Result<Sse, (u16, Value)> {
        let resp = w.http.get(url(w, "/v1/approvals/events")).bearer_auth(bearer).send().await.unwrap();
        if resp.status() != 200 {
            let status = resp.status().as_u16();
            return Err((status, resp.json().await.unwrap_or(Value::Null)));
        }
        Ok(Sse { resp, buf: String::new() })
    }

    /// The next frame, or `None` when the stream ended (or nothing came within `HANG`).
    async fn frame(&mut self) -> Option<String> {
        loop {
            if let Some(at) = self.buf.find("\n\n") {
                let frame = self.buf[..at].to_string();
                self.buf.drain(..at + 2);
                return Some(frame);
            }
            match tokio::time::timeout(HANG, self.resp.chunk()).await {
                Ok(Ok(Some(chunk))) => self.buf.push_str(&String::from_utf8_lossy(&chunk)),
                _ => return None,
            }
        }
    }

    /// The next non-comment frame as `(event, data)`.
    async fn event(&mut self) -> (String, Value) {
        loop {
            let frame = self.frame().await.expect("the stream ended");
            if frame.starts_with(':') {
                continue;
            }
            let field = |name: &str| frame.lines().find_map(|l| l.strip_prefix(name)).map(|s| s.trim().to_string());
            let data = field("data:").unwrap_or_default();
            return (field("event:").unwrap_or_default(), serde_json::from_str(&data).unwrap());
        }
    }
}

#[tokio::test]
async fn stream_sends_snapshot_then_created_then_resolved_without_arguments() {
    let w = world(vec![batch("c1"), batch("c2"), done(), done()]).await;
    let (r1, id1, sha1) = start(&w, "c1").await;
    let mut sse = Sse::open(&w, &w.token).await.expect("stream opens");
    let (name, snapshot) = sse.event().await;
    assert_eq!(name, "snapshot");
    assert_eq!(snapshot["items"].as_array().unwrap().len(), 1);
    assert_eq!(snapshot["items"][0]["id"], id1.to_string());
    assert!(snapshot["items"][0].get("arguments").is_none());

    let (r2, id2, sha2) = start(&w, "c2").await;
    let (name, created) = sse.event().await;
    assert_eq!((name.as_str(), created["id"].as_str()), ("approval.created", Some(id2.to_string().as_str())));
    assert_eq!(created["state"], "pending");
    assert!(created.get("arguments").is_none());

    assert_eq!(decide(&w, id1, "approve", &sha1).await.0, 200);
    let (name, resolved) = sse.event().await;
    assert_eq!((name.as_str(), resolved["id"].as_str()), ("approval.resolved", Some(id1.to_string().as_str())));
    assert_eq!((resolved["state"].as_str(), resolved["resolution"].as_str()), (Some("approved"), Some("api")));
    assert!(resolved.get("arguments").is_none());
    assert_eq!(decide(&w, id2, "deny", &sha2).await.0, 200);
    let (name, resolved) = sse.event().await;
    assert_eq!((name.as_str(), resolved["state"].as_str()), ("approval.resolved", Some("denied")));
    finish(&w, r1).await;
    finish(&w, r2).await;
}

#[tokio::test]
async fn stream_only_carries_the_callers_events() {
    let w = world(vec![batch("c1"), done()]).await;
    let bob = insert_user(&w.pool, "bob").await;
    seed_password(&w.pool, bob).await;
    let bob_token = common::http_login(w.addr, "bob", PASSWORD).await;
    let mut sse = Sse::open(&w, &bob_token).await.expect("stream opens");
    assert_eq!(sse.event().await.0, "snapshot");
    let (r, id, sha) = start(&w, "c1").await;
    assert_eq!(decide(&w, id, "approve", &sha).await.0, 200);
    finish(&w, r).await;
    // Bob saw neither event: his stream's next frame is a keepalive comment or nothing at all within a short wait.
    let quiet = tokio::time::timeout(Duration::from_millis(500), sse.frame()).await;
    assert!(quiet.is_err(), "bob's stream got a frame for alice's approval: {quiet:?}");
}

#[tokio::test]
async fn stream_caps_return_429_too_many_streams() {
    let w = world_with(vec![], Duration::from_secs(60), |s| s.with_approval_stream_caps(3, 2)).await;
    let bob = insert_user(&w.pool, "bob").await;
    seed_password(&w.pool, bob).await;
    let bob_token = common::http_login(w.addr, "bob", PASSWORD).await;
    let mut a1 = Sse::open(&w, &w.token).await.expect("first");
    let a2 = Sse::open(&w, &w.token).await.expect("second");
    assert_eq!(a1.event().await.0, "snapshot");
    // Per principal.
    let (status, v) = Sse::open(&w, &w.token).await.err().expect("third of alice is refused");
    assert_eq!((status, v["code"].as_str()), (429, Some("too_many_streams")));
    // Per process: bob is under his own cap but the process is at 3 after his first.
    let b1 = Sse::open(&w, &bob_token).await.expect("bob's first");
    let (status, v) = Sse::open(&w, &bob_token).await.err().expect("the process cap");
    assert_eq!((status, v["code"].as_str()), (429, Some("too_many_streams")));
    // A closed stream frees its slot.
    drop(a2);
    drop(b1);
    tokio::time::timeout(HANG, async {
        loop {
            if Sse::open(&w, &w.token).await.is_ok() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("a closed stream never freed its permit");
}

#[tokio::test]
async fn stream_closes_when_the_credential_is_revoked() {
    let w = world_with(vec![], Duration::from_secs(60), |s| s.with_approval_keepalive(Duration::from_millis(200))).await;
    let (key_id, approvals_key) = mint_key(&w, "ci", true).await;
    let mut sse = Sse::open(&w, &approvals_key).await.expect("stream opens");
    assert_eq!(sse.event().await.0, "snapshot");
    let ka = sse.frame().await.expect("a keepalive arrives");
    assert!(ka.starts_with(": keepalive") || ka.starts_with(":keepalive"), "{ka:?}");
    let r = w.http.delete(url(&w, &format!("/admin/users/alice/api-keys/{key_id}"))).bearer_auth(&w.token).send().await.unwrap();
    assert_eq!(r.status(), 204);
    // The next re-check fails and the stream ends.
    tokio::time::timeout(Duration::from_secs(10), async {
        while sse.frame().await.is_some() {}
    })
    .await
    .expect("the stream outlived its revoked key");
}

#[tokio::test]
async fn anonymous_approvals_never_appear() {
    let w = world(vec![]).await;
    let anon = kubeclaw_store::ANONYMOUS_PRINCIPAL;
    let id = Uuid::new_v4();
    ar::insert(
        &w.pool,
        &NewApproval {
            id,
            principal: anon,
            turn_id: "t".into(),
            channel_instance: CHAN.into(),
            conversation_ref: "c".into(),
            tool: "mail__send".into(),
            source: json!({"kind": "capability", "capability": "mail"}),
            reasons: json!([{"kind": "approval_tools"}]),
            rewritten_by: None,
            arguments_sha256: "0".repeat(64),
            expires_at: chrono::Utc::now() + chrono::Duration::minutes(2),
        },
    )
    .await
    .unwrap();
    ar::resolve_row(&w.pool, id, "denied", "channel").await.unwrap();
    let (_, all) = get(&w, "/v1/approvals").await;
    assert!(all["items"].as_array().unwrap().is_empty());
    assert_eq!(get(&w, &format!("/v1/approvals/{id}")).await.0, 404);
    assert_eq!(decide(&w, id, "approve", &"0".repeat(64)).await.0, 404);
    let mut sse = Sse::open(&w, &w.token).await.expect("stream opens");
    assert_eq!(sse.event().await.1["items"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn stale_pending_row_is_reported_cancelled_record_failed() {
    let w = world(vec![]).await;
    let id = Uuid::new_v4();
    ar::insert(
        &w.pool,
        &NewApproval {
            id,
            principal: w.alice.0,
            turn_id: "t".into(),
            channel_instance: CHAN.into(),
            conversation_ref: "c".into(),
            tool: "mail__send".into(),
            source: json!({"kind": "capability", "capability": "mail"}),
            reasons: json!([{"kind": "approval_tools"}]),
            rewritten_by: None,
            arguments_sha256: "0".repeat(64),
            expires_at: chrono::Utc::now() + chrono::Duration::minutes(2),
        },
    )
    .await
    .unwrap();
    // Its deadline passed long ago and nothing registered holds it.
    sqlx::query("UPDATE approval_request SET expires_at = now() - interval '60 seconds' WHERE id = $1")
        .bind(id)
        .execute(&w.pool)
        .await
        .unwrap();
    let (_, pending) = get(&w, "/v1/approvals?state=pending").await;
    assert!(pending["items"].as_array().unwrap().is_empty(), "nothing live is pending");
    let (_, all) = get(&w, "/v1/approvals").await;
    assert_eq!((all["items"][0]["state"].as_str(), all["items"][0]["resolution"].as_str()), (Some("cancelled"), Some("record_failed")));
    let (status, one) = get(&w, &format!("/v1/approvals/{id}")).await;
    assert_eq!((status, one["state"].as_str(), one["resolution"].as_str()), (200, Some("cancelled"), Some("record_failed")));
    assert!(one.get("arguments").is_none());
    let (status, v) = decide(&w, id, "approve", &"0".repeat(64)).await;
    assert_eq!((status, v["code"].as_str(), v["state"].as_str()), (409, Some("not_pending"), Some("cancelled")));
    // The read closed the stored row itself.
    assert_eq!(settled_rows(&w.pool).await, vec![("cancelled".to_string(), Some("record_failed".to_string()))]);
}

#[tokio::test]
async fn list_pages_newest_first_with_a_cursor() {
    let w = world(vec![]).await;
    let mut ids = Vec::new();
    for i in 0..3 {
        let id = Uuid::new_v4();
        ar::insert(
            &w.pool,
            &NewApproval {
                id,
                principal: w.alice.0,
                turn_id: format!("t{i}"),
                channel_instance: CHAN.into(),
                conversation_ref: "c".into(),
                tool: "mail__send".into(),
                source: json!({"kind": "registry"}),
                reasons: json!([]),
                rewritten_by: None,
                arguments_sha256: "0".repeat(64),
                expires_at: chrono::Utc::now() + chrono::Duration::minutes(2),
            },
        )
        .await
        .unwrap();
        ar::resolve_row(&w.pool, id, "denied", "channel").await.unwrap();
        ids.push(id.to_string());
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let (_, p1) = get(&w, "/v1/approvals?state=denied&limit=2").await;
    let got1: Vec<&str> = p1["items"].as_array().unwrap().iter().map(|i| i["id"].as_str().unwrap()).collect();
    assert_eq!(got1, vec![ids[2].as_str(), ids[1].as_str()]);
    let cursor = p1["next_cursor"].as_str().unwrap().to_string();
    let (_, p2) = get(&w, &format!("/v1/approvals?state=denied&limit=2&cursor={cursor}")).await;
    assert_eq!(p2["items"][0]["id"], ids[0]);
    assert!(p2["next_cursor"].is_null());
}

#[tokio::test]
async fn a_just_decided_approval_is_never_reported_stale() {
    let w = world(vec![batch("c1"), done()]).await;
    let (r, id, sha) = start(&w, "c1").await;
    // The decision removes the registry entry, but the row write is held back.
    set_test_resolve_delay(Some((id, Duration::from_millis(1500))));
    let (res, _ack) = {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let res = w.deps.turn_control.approvals().decide_by_id(
            id,
            kubeclaw_coordinator::turn::approval::IdCheck::Api { principal: w.alice, arguments_sha256: &sha },
            kubeclaw_coordinator::turn::approval::Decision::Approve,
            false,
            kubeclaw_coordinator::turn::approval::Surface::Api,
            Some(tx),
        );
        (res, rx)
    };
    assert_eq!(res, Ok(()));
    assert!(!w.deps.turn_control.approvals().registered(id));
    assert_eq!(rows(&w.pool).await, vec![("pending".to_string(), None)]);
    let (status, one) = get(&w, &format!("/v1/approvals/{id}")).await;
    assert_eq!((status, one["state"].as_str()), (200, Some("pending")));
    let (_, all) = get(&w, "/v1/approvals").await;
    assert_eq!(all["items"][0]["state"], "pending");
    let (status, v) = decide(&w, id, "approve", &sha).await;
    assert_eq!((status, v["code"].as_str(), v["state"].as_str()), (409, Some("not_pending"), Some("pending")));
    finish(&w, r).await;
    set_test_resolve_delay(None);
    assert_eq!(settled_rows(&w.pool).await, vec![("approved".to_string(), Some("api".to_string()))]);
}

#[tokio::test]
async fn stream_closes_when_the_key_loses_its_approvals_flag() {
    let w = world_with(vec![], Duration::from_secs(60), |s| s.with_approval_keepalive(Duration::from_millis(200))).await;
    let (_, approvals_key) = mint_key(&w, "ci", true).await;
    let mut sse = Sse::open(&w, &approvals_key).await.expect("stream opens");
    assert_eq!(sse.event().await.0, "snapshot");
    sqlx::query("UPDATE admin_api_key SET approvals = false").execute(&w.pool).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while sse.frame().await.is_some() {}
    })
    .await
    .expect("the stream outlived its approvals flag");
}

#[tokio::test]
async fn the_stream_is_exempt_from_the_request_timeout() {
    let w = world_with(vec![], Duration::from_secs(60), |s| {
        s.with_request_timeout(Duration::from_secs(1)).with_approval_keepalive(Duration::from_millis(300))
    })
    .await;
    let mut sse = Sse::open(&w, &w.token).await.expect("stream opens");
    assert_eq!(sse.event().await.0, "snapshot");
    let started = std::time::Instant::now();
    while started.elapsed() < Duration::from_millis(1700) {
        let f = sse.frame().await.expect("the stream was cut by the request timeout");
        assert!(f.starts_with(':'), "{f:?}");
    }
}
