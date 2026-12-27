//! The Job-side task routes (docs/specs/2026-10-30-v2-task-progress-and-output.md 4.2-4.4): the real gateway router over a real
//! Postgres, driven over HTTP with task-mode delegations whose `via` is `tool:<name>`.
mod common;
use common::gateway_code;

use kubeclaw_broker::{DelegationClaims, DelegationMode, KeyRing};
use kubeclaw_coordinator::gateway::{router, GatewayConfig, GatewayState};
use kubeclaw_coordinator::turn::live::LiveTurns;
use kubeclaw_policy::SqlPolicyEngine;
use kubeclaw_store::conversation::load_or_create_conversation;
use kubeclaw_store::task::{self, CreateOutcome, NewTask, TaskId};
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sha2::Digest;
use sqlx::PgPool;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

const HANG: Duration = Duration::from_secs(30);
const MIB: usize = 1024 * 1024;

struct Gw {
    addr: std::net::SocketAddr,
    pool: PgPool,
    ring: KeyRing,
    user: Uuid,
    _g: kubeclaw_test_support::Guard,
}

/// Tools: `rep` (background, reporting, empty uses), `att` (background, uses.attachments, NO reporting), `plain` (background only).
/// Capability `echo` is registered (the `/mcp` row needs one the token does not declare).
async fn world_with(tune: impl FnOnce(GatewayState) -> GatewayState) -> Gw {
    let (pool, g) = kubeclaw_test_support::fresh_db_with(sqlx::postgres::PgPoolOptions::new().max_connections(10)).await;
    let ring = KeyRing::generate("k1");
    let state = GatewayState::try_new(
        pool.clone(),
        Arc::new(SqlPolicyEngine::new(pool.clone())),
        Some(ring.clone()),
        Arc::new(LiveTurns::default()),
        // embeddings and chat are CONFIGURED so a request for either gets past `Op::route` and body validation to admission (P6)
        GatewayConfig::from_lookup(|k| match k {
            "KUBECLAW_GATEWAY_EMBEDDINGS_UPSTREAM" => Some("embeddings".to_string()),
            "KUBECLAW_GATEWAY_EMBEDDINGS_MODELS" => Some("m".to_string()),
            "KUBECLAW_GATEWAY_CHAT_UPSTREAM" => Some("chat".to_string()),
            "KUBECLAW_GATEWAY_CHAT_MODELS" => Some("m".to_string()),
            _ => None,
        })
        .unwrap()
        .with_default_model("m"),
        "http://127.0.0.1:1",
    )
    .unwrap();
    let app = router(Arc::new(tune(state)));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    common::insert_channel(&pool, "chan").await;
    let user: Uuid = sqlx::query_scalar(r#"INSERT INTO "user" (username, kind, status) VALUES ('u', 'human', 'active') RETURNING id"#)
        .fetch_one(&pool)
        .await
        .unwrap();
    common::insert_background_tool(&pool, "rep", 3600, json!({})).await;
    sqlx::query("UPDATE tool_manifest SET background_reporting = true WHERE name = 'rep'").execute(&pool).await.unwrap();
    common::insert_background_tool(&pool, "att", 3600, json!({"attachments": true})).await;
    common::insert_background_tool(&pool, "plain", 3600, json!({})).await;
    common::seed_capability(&pool, "echo", "http://echo.test/mcp", &[]).await; // registered, never declared by any test token (/mcp row)
    load_or_create_conversation(&pool, "chan", "conv").await.unwrap();
    Gw { addr, pool, ring, user, _g: g }
}

async fn world() -> Gw {
    world_with(|s| s).await
}

async fn new_job_for(gw: &Gw, tool: &str, principal: Uuid, instance: &str) -> TaskId {
    let conv = load_or_create_conversation(&gw.pool, instance, "conv").await.unwrap();
    let id = Uuid::new_v4();
    let ext = task::job_external_id(id);
    match task::create_task(
        &gw.pool,
        &NewTask {
            scope_from: None,
            budget: None,
            max_running_per_principal: kubeclaw_store::task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
            chain_depth: 0,
            source: "job",
            id: Some(id),
            global_cap: Some(1000),
            capability: tool,
            external_id: &ext,
            principal: PrincipalId(principal),
            channel_instance: instance,
            conversation_ref: "conv",
            conversation_id: conv.0,
            origin_turn_id: "t",
            description: "background tool",
            deadline_seconds: 3600,
            refuse: None,
            origin_tool: None,
            parent: None,
        },
    )
    .await
    .unwrap()
    {
        CreateOutcome::Created(r) => r.id,
        other => panic!("{other:?}"),
    }
}

async fn new_job(gw: &Gw, tool: &str) -> TaskId {
    new_job_for(gw, tool, gw.user, "chan").await
}

fn claims(gw: &Gw, tool: &str, id: TaskId) -> DelegationClaims {
    DelegationClaims { tree: None, cid: None,
        agent_run: None,
        guard_hops: None,
        sub: gw.user.to_string(),
        via: format!("tool:{tool}"),
        mode: DelegationMode::Task,
        turn_id: None,
        channel_instance: Some("chan".into()),
        conversation_ref: Some("conv".into()),
        depth: 1,
        epoch: Some(0),
        task_id: Some(id.0.to_string()),
        scope: kubeclaw_broker::ScopeClaim::Unscoped,
    }
}

fn mint(gw: &Gw, c: &DelegationClaims) -> String {
    gw.ring.mint_delegation(c, Duration::from_secs(3600)).unwrap()
}

fn token(gw: &Gw, tool: &str, id: TaskId) -> String {
    mint(gw, &claims(gw, tool, id))
}

struct Reply {
    status: u16,
    retry_after: Option<String>,
    body: String,
}

async fn post_raw(gw: &Gw, path: &str, token: &str, content_type: Option<&str>, body: Vec<u8>) -> Reply {
    let mut req = reqwest::Client::new().post(format!("http://{}{path}", gw.addr)).header("x-kubeclaw-delegation", token);
    if let Some(ct) = content_type {
        req = req.header("content-type", ct);
    }
    let r = tokio::time::timeout(HANG, req.body(body).send()).await.expect("no hang").unwrap();
    let status = r.status().as_u16();
    let retry_after = r.headers().get("retry-after").map(|v| v.to_str().unwrap().to_string());
    Reply { status, retry_after, body: r.text().await.unwrap() }
}

/// Sends only the request head of a POST that announces `content_length` body bytes and then NEVER sends them; returns what the
/// server answered within 5 s (P8: a refusal that is decided before the body is read arrives without it).
async fn headers_only(gw: &Gw, path: &str, token: &str, content_length: usize) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut s = tokio::net::TcpStream::connect(gw.addr).await.unwrap();
    let head = format!(
        "POST {path} HTTP/1.1\r\nhost: gateway\r\nx-kubeclaw-delegation: {token}\r\ncontent-type: text/plain\r\ncontent-length: {content_length}\r\n\r\n"
    );
    s.write_all(head.as_bytes()).await.unwrap();
    let mut buf = vec![0u8; 4096];
    let n = tokio::time::timeout(Duration::from_secs(5), s.read(&mut buf))
        .await
        .expect("the refusal must arrive although the body never does")
        .unwrap();
    String::from_utf8_lossy(&buf[..n]).into_owned()
}

async fn progress(gw: &Gw, token: &str, body: &str) -> Reply {
    post_raw(gw, "/v1/tasks/self/progress", token, Some("application/json"), body.as_bytes().to_vec()).await
}

async fn chunk(gw: &Gw, token: &str, offset: usize, bytes: &[u8]) -> Reply {
    post_raw(gw, &format!("/v1/tasks/self/output?offset={offset}"), token, Some("text/plain; charset=utf-8"), bytes.to_vec()).await
}

async fn finish(gw: &Gw, token: &str) -> Reply {
    post_raw(gw, "/v1/tasks/self/output/finish", token, None, Vec::new()).await
}

fn json_of(r: &Reply) -> Value {
    serde_json::from_str(&r.body).unwrap_or_else(|_| panic!("not JSON: {}", r.body))
}

async fn scalar<T>(pool: &PgPool, sql: &str) -> T
where
    T: Send + Unpin + for<'r> sqlx::Decode<'r, sqlx::Postgres> + sqlx::Type<sqlx::Postgres>,
{
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

#[tokio::test]
async fn progress_from_a_job_delegation_is_stored_rate_limited_validated_and_gone_after_a_cancel() {
    let gw = world().await;
    let id = new_job(&gw, "rep").await;
    let tok = token(&gw, "rep", id);
    let r = progress(&gw, &tok, r#"{"note":"scanned 3 of 12"}"#).await;
    assert_eq!((r.status, json_of(&r)), (200, json!({"status": "recorded", "task_id": id.0.to_string()})));
    let row = task::get_task(&gw.pool, id).await.unwrap().unwrap();
    assert_eq!(row.progress_note.as_deref(), Some("scanned 3 of 12"));
    assert!(row.progress_at.is_some());
    // the second note within 10 s: 429 with a whole-second Retry-After >= 1 and the fixed code
    let r = progress(&gw, &tok, r#"{"note":"scanned 4 of 12"}"#).await;
    assert_eq!((r.status, gateway_code(&r.body).as_str()), (429, "task_progress_rate_limited"));
    assert!(r.retry_after.as_deref().unwrap().parse::<u64>().unwrap() >= 1);
    assert_eq!(task::get_task(&gw.pool, id).await.unwrap().unwrap().progress_note.as_deref(), Some("scanned 3 of 12"));
    // validation (each against a fresh interval): 400s, 413, then a good note is accepted again
    sqlx::query("UPDATE task SET progress_at = now() - interval '11 seconds' WHERE id = $1").bind(id.0).execute(&gw.pool).await.unwrap();
    for (why, body) in [
        ("empty", r#"{"note":"  "}"#.to_string()),
        ("missing", r#"{}"#.to_string()),
        ("not a string", r#"{"note": 5}"#.to_string()),
        ("201 chars", format!(r#"{{"note":"{}"}}"#, "x".repeat(201))),
        ("control char", "{\"note\":\"a\\nb\"}".to_string()),
        ("duplicate key", r#"{"note":"a","note":"b"}"#.to_string()),
        ("not json", "nope".to_string()),
    ] {
        let r = progress(&gw, &tok, &body).await;
        assert_eq!(r.status, 400, "{why}: {}", r.body);
    }
    let big = format!(r#"{{"note":"a","pad":"{}"}}"#, "x".repeat(5000));
    assert_eq!(progress(&gw, &tok, &big).await.status, 413, "over 4 KiB");
    assert_eq!(progress(&gw, &tok, &format!(r#"{{"note":"{}"}}"#, "y".repeat(200))).await.status, 200, "200 chars is the maximum (positive control)");
    // a cancelled task: the empty 404 and NO audit row written for it
    task::admin_cancel_task(&gw.pool, id, PrincipalId(gw.user)).await.unwrap();
    let audited = scalar::<i64>(&gw.pool, "SELECT count(*) FROM authz_audit").await;
    let r = progress(&gw, &tok, r#"{"note":"late"}"#).await;
    assert_eq!((r.status, r.body.as_str()), (404, ""));
    assert_eq!(scalar::<i64>(&gw.pool, "SELECT count(*) FROM authz_audit").await, audited, "the 404 writes no audit row");
}

#[tokio::test]
async fn the_admission_matrix_refuses_in_the_documented_order_with_deny_rows_only_after_a_verified_sub() {
    let gw = world().await;
    let id = new_job(&gw, "rep").await;
    let deny_rows = |gw: &Gw| {
        let pool = gw.pool.clone();
        async move { scalar::<i64>(&pool, "SELECT count(*) FROM authz_audit WHERE verdict = 'deny'").await }
    };
    let try_token = |gw: &Gw, t: String| {
        let (addr, t) = (gw.addr, t);
        async move {
            let r = reqwest::Client::new()
                .post(format!("http://{addr}/v1/tasks/self/progress"))
                .header("x-kubeclaw-delegation", t)
                .header("content-type", "application/json")
                .body(r#"{"note":"n"}"#)
                .send()
                .await
                .unwrap();
            (r.status().as_u16(), r.text().await.unwrap())
        }
    };
    // (case, token, expected status, expected code, a deny row is written)
    let mut service = claims(&gw, "rep", id);
    service.mode = DelegationMode::Service;
    service.via = "capability:echo".into();
    service.task_id = None;
    service.channel_instance = None;
    service.conversation_ref = None;
    let mut cap_via = claims(&gw, "rep", id);
    cap_via.via = "capability:echo".into();
    let mut empty_via = claims(&gw, "rep", id);
    empty_via.via = "tool:".into();
    let mut deep = claims(&gw, "rep", id);
    deep.depth = 2;
    // (P5: a task-mode claim without a task_id cannot be minted at all, `check_delegation_shape` refuses it, so there is no such case.)
    let mut bad_task = claims(&gw, "rep", id);
    bad_task.task_id = Some("not-a-uuid".into());
    for (case, c, status, code) in [
        ("a capability service token", service, 403, "wrong_kind"),
        ("a capability via on a task token", cap_via, 403, "via_unknown"),
        ("an empty tool name", empty_via, 403, "via_unknown"),
        ("depth 2", deep, 403, "wrong_kind"),
        ("a malformed task_id", bad_task, 401, "invalid_token"),
    ] {
        let before = deny_rows(&gw).await;
        let (s, body) = try_token(&gw, mint(&gw, &c)).await;
        assert_eq!((s, gateway_code(&body).as_str()), (status, code), "{case}: {body}");
        assert_eq!(deny_rows(&gw).await, before + 1, "{case}: one deny row after a verified sub");
    }
    // a bad token is refused before any principal is known: 401, no row
    let before = deny_rows(&gw).await;
    let (s, body) = try_token(&gw, "garbage".into()).await;
    assert_eq!((s, gateway_code(&body).as_str()), (401, "invalid_token"));
    assert_eq!(deny_rows(&gw).await, before);

    // the empty 404s: no audit, no body
    let other_user: Uuid = sqlx::query_scalar(r#"INSERT INTO "user" (username, kind, status) VALUES ('v', 'human', 'active') RETURNING id"#)
        .fetch_one(&gw.pool)
        .await
        .unwrap();
    let foreign = new_job_for(&gw, "rep", other_user, "chan").await;
    common::insert_channel(&gw.pool, "chan2").await;
    let foreign_instance = new_job_for(&gw, "rep", gw.user, "chan2").await;
    let cap_row = common::create_task_row(&gw.pool, PrincipalId(gw.user), "chan", "conv", "echo", "e-1", None).await;
    let other_tool = new_job(&gw, "plain").await;
    let mut cases: Vec<(&str, DelegationClaims)> = Vec::new();
    cases.push(("a foreign principal's task id", claims(&gw, "rep", foreign)));
    let mut c = claims(&gw, "rep", foreign_instance);
    c.channel_instance = Some("chan".into());
    cases.push(("a task of another channel instance under my claim", c));
    cases.push(("a capability (non-job) row", claims(&gw, "rep", cap_row.id)));
    cases.push(("a token whose via names another tool than the row", claims(&gw, "rep", other_tool)));
    cases.push(("an unknown task id", claims(&gw, "rep", TaskId(Uuid::new_v4()))));
    for (case, c) in cases {
        let before = deny_rows(&gw).await;
        let (s, body) = try_token(&gw, mint(&gw, &c)).await;
        assert_eq!((s, body.as_str()), (404, ""), "{case}");
        assert_eq!(deny_rows(&gw).await, before, "{case}: no audit row");
    }
    // the manifest checks
    let att = new_job(&gw, "att").await;
    let (s, body) = try_token(&gw, token(&gw, "att", att)).await;
    assert_eq!((s, gateway_code(&body).as_str()), (403, "not_declared"), "a tool with uses.attachments but NO reporting");
    sqlx::query("DELETE FROM tool_manifest WHERE name = 'plain'").execute(&gw.pool).await.unwrap();
    let (s, body) = try_token(&gw, token(&gw, "plain", other_tool)).await;
    assert_eq!((s, gateway_code(&body).as_str()), (403, "via_unknown"), "the manifest is gone");
    // a disabled principal
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#).bind(gw.user).execute(&gw.pool).await.unwrap();
    let (s, body) = try_token(&gw, token(&gw, "rep", id)).await;
    assert_eq!((s, gateway_code(&body).as_str()), (403, "principal_disabled"));
    sqlx::query(r#"UPDATE "user" SET status = 'active' WHERE id = $1"#).bind(gw.user).execute(&gw.pool).await.unwrap();
    // positive control: the plain reporting task is admitted
    let (s, body) = try_token(&gw, token(&gw, "rep", id)).await;
    assert_eq!(s, 200, "{body}");
}

#[tokio::test]
async fn narrowing_reporting_stops_the_next_call_and_restoring_it_resumes() {
    let gw = world().await;
    let id = new_job(&gw, "rep").await;
    let tok = token(&gw, "rep", id);
    assert_eq!(chunk(&gw, &tok, 0, b"abc").await.status, 200);
    sqlx::query("UPDATE tool_manifest SET background_reporting = false WHERE name = 'rep'").execute(&gw.pool).await.unwrap();
    let r = chunk(&gw, &tok, 3, b"def").await;
    assert_eq!((r.status, gateway_code(&r.body).as_str()), (403, "not_declared"));
    assert_eq!(scalar::<String>(&gw.pool, &format!("SELECT status FROM task WHERE id = '{}'", id.0)).await, "running", "a re-registration never cancels");
    sqlx::query("UPDATE tool_manifest SET background_reporting = true WHERE name = 'rep'").execute(&gw.pool).await.unwrap();
    assert_eq!(chunk(&gw, &tok, 3, b"def").await.status, 200);
}

#[tokio::test]
async fn a_reporting_only_token_is_refused_by_every_other_route() {
    // P6: the gateway has embeddings and chat configured and capability `echo` registered (`world_with`), and every row sends a body
    // that is valid for ITS route, so each request gets past `Op::route` and body validation and is refused by ADMISSION.
    let gw = world().await;
    let id = new_job(&gw, "rep").await;
    let tok = token(&gw, "rep", id);
    let ext = task::job_external_id(id.0);
    let messages = br#"{"model":"m","max_tokens":1,"messages":[{"role":"user","content":"x"}]}"#.to_vec();
    let embeddings = br#"{"model":"m","input":"x"}"#.to_vec();
    let mcp = br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"echo__ping","arguments":{}}}"#.to_vec();
    let note = br#"{"note":"x"}"#.to_vec();
    let rows: Vec<(String, Vec<u8>, &str)> = vec![
        ("/v1/messages".into(), messages.clone(), "not_declared"),
        ("/v1/embeddings".into(), embeddings, "not_declared"),
        ("/v1/chat/completions".into(), messages, "not_declared"),
        ("/mcp".into(), mcp, "not_declared"),
        (format!("/v1/tasks/{ext}/complete"), note.clone(), "wrong_kind"),
        (format!("/v1/tasks/{ext}/delegation"), note.clone(), "wrong_kind"),
        (format!("/v1/tasks/{ext}/progress"), note.clone(), "wrong_kind"),
        // matchit backtracks from the static `self` segment to `:external_id` (plan-time check (a)): only progress / output / finish
        // are the self routes; `complete`, an upper-case SELF and a merely `self`-prefixed id still reach the capability handlers
        ("/v1/tasks/self/complete".into(), note.clone(), "wrong_kind"),
        ("/v1/tasks/self/delegation".into(), note.clone(), "wrong_kind"),
        ("/v1/tasks/SELF/progress".into(), note.clone(), "wrong_kind"),
        ("/v1/tasks/selfie/progress".into(), note, "wrong_kind"),
    ];
    for (path, body, code) in rows {
        let r = post_raw(&gw, &path, &tok, Some("application/json"), body).await;
        assert_eq!((r.status, gateway_code(&r.body).as_str()), (403, code), "{path}: {}", r.body);
    }
    let r = reqwest::Client::new()
        .get(format!("http://{}/v1/attachments/att_000000000000", gw.addr))
        .header("x-kubeclaw-delegation", &tok)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 403, "the attachments route checks the live uses: {}", r.text().await.unwrap());
    // the list of a capability's own tasks refuses it as well (GET, so it is outside the POST rows above)
    let r = reqwest::Client::new()
        .get(format!("http://{}/v1/tasks", gw.addr))
        .header("x-kubeclaw-delegation", &tok)
        .send()
        .await
        .unwrap();
    let (status, body) = (r.status().as_u16(), r.text().await.unwrap());
    assert_eq!((status, gateway_code(&body).as_str()), (403, "wrong_kind"), "{body}");
    // positive controls: the token itself is good (the self route admits it) and a GET on a self route is a 405 (the route exists)
    assert_eq!(progress(&gw, &tok, r#"{"note":"x"}"#).await.status, 200);
    let r = reqwest::Client::new().get(format!("http://{}/v1/tasks/self/progress", gw.addr)).send().await.unwrap();
    assert_eq!(r.status().as_u16(), 405);
}

#[tokio::test]
async fn a_capability_service_token_and_a_foreign_task_token_are_refused_by_the_self_routes() {
    let gw = world().await;
    let id = new_job(&gw, "rep").await;
    let mut svc = claims(&gw, "rep", id);
    svc.mode = DelegationMode::Service;
    svc.via = "capability:echo".into();
    svc.task_id = None;
    svc.channel_instance = None;
    svc.conversation_ref = None;
    let svc = mint(&gw, &svc);
    for (what, r) in [
        ("progress", progress(&gw, &svc, r#"{"note":"x"}"#).await),
        ("chunk", chunk(&gw, &svc, 0, b"x").await),
        ("finish", finish(&gw, &svc).await),
    ] {
        assert_eq!((r.status, gateway_code(&r.body).as_str()), (403, "wrong_kind"), "{what}");
    }
    assert_eq!(scalar::<i64>(&gw.pool, "SELECT output_staged FROM task").await, 0);
}

#[tokio::test]
async fn the_chunk_protocol_assembles_nine_mib_in_order_and_resumes_after_a_lost_response() {
    let gw = world().await;
    let id = new_job(&gw, "rep").await;
    let tok = token(&gw, "rep", id);
    let mut all = Vec::new();
    for i in 0..9 * MIB / 16 {
        all.extend_from_slice(format!("{i:015}\n").as_bytes());
    }
    let (a, rest) = all.split_at(4 * MIB);
    let (b, c) = rest.split_at(4 * MIB);
    let r = chunk(&gw, &tok, 0, a).await;
    assert_eq!((r.status, json_of(&r)), (200, json!({"status": "staged", "task_id": id.0.to_string(), "size": 4 * MIB})));
    // the response of the next chunk is "lost": the Job sends it again and is told where to resume
    assert_eq!(chunk(&gw, &tok, 4 * MIB, b).await.status, 200);
    let r = chunk(&gw, &tok, 4 * MIB, b).await;
    assert_eq!((r.status, json_of(&r)), (409, json!({"code": "offset_mismatch", "size": 8 * MIB})));
    assert_eq!(chunk(&gw, &tok, 8 * MIB, c).await.status, 200);
    let r = finish(&gw, &tok).await;
    let want = format!("{:x}", sha2::Sha256::digest(&all));
    assert_eq!((r.status, json_of(&r)), (200, json!({"status": "finished", "task_id": id.0.to_string(), "size": 9 * MIB, "sha256": want})));
    let (mime, size): (String, i64) = sqlx::query_as("SELECT mime, size FROM blob WHERE channel_instance_id = 'chan' AND sha256 = $1")
        .bind(&want)
        .fetch_one(&gw.pool)
        .await
        .unwrap();
    assert_eq!((mime.as_str(), size), ("text/plain", 9 * MIB as i64));
    // a second finish and a late chunk are 409 already_finished
    let r = finish(&gw, &tok).await;
    assert_eq!((r.status, json_of(&r)), (409, json!({"code": "already_finished"})));
    let r = chunk(&gw, &tok, 9 * MIB, b"x").await;
    assert_eq!((r.status, json_of(&r)), (409, json!({"code": "already_finished"})));
}

#[tokio::test]
async fn finish_answers_empty_output_and_output_not_utf8_and_both_reset_staging() {
    let gw = world().await;
    let id = new_job(&gw, "rep").await;
    let tok = token(&gw, "rep", id);
    let r = finish(&gw, &tok).await;
    assert_eq!((r.status, json_of(&r)), (400, json!({"code": "empty_output"})));
    assert_eq!(chunk(&gw, &tok, 0, &[b'o', b'k', 0xC3]).await.status, 200, "a chunk may end mid-character");
    let r = finish(&gw, &tok).await;
    assert_eq!((r.status, json_of(&r)), (400, json!({"code": "output_not_utf8"})));
    assert_eq!(chunk(&gw, &tok, 0, "ok \u{20ac}".as_bytes()).await.status, 200, "restarted from offset 0");
    assert_eq!(finish(&gw, &tok).await.status, 200);
}

#[tokio::test]
async fn the_chunk_bodies_at_the_limit_are_accepted_and_one_byte_over_is_refused() {
    let gw = world().await;
    let id = new_job(&gw, "rep").await;
    let tok = token(&gw, "rep", id);
    assert_eq!(chunk(&gw, &tok, 0, &vec![b'a'; 4 * MIB]).await.status, 200, "exactly 4 MiB");
    let r = chunk(&gw, &tok, 4 * MIB, &vec![b'a'; 4 * MIB + 1]).await;
    assert_eq!((r.status, gateway_code(&r.body).as_str()), (413, "request_too_large"), "4 MiB + 1 (inside the read cap, over the chunk cap)");
    let r = chunk(&gw, &tok, 4 * MIB, &vec![b'a'; 4 * MIB + 2048]).await;
    assert_eq!((r.status, gateway_code(&r.body).as_str()), (413, "request_too_large"), "over the read cap");
    let r = chunk(&gw, &tok, 4 * MIB, b"").await;
    assert_eq!(r.status, 400, "an empty body");
    for (why, path, ct) in [
        ("no offset", "/v1/tasks/self/output", Some("text/plain")),
        ("two offsets", "/v1/tasks/self/output?offset=4194304&offset=4194304", Some("text/plain")),
        ("19 digits", "/v1/tasks/self/output?offset=1000000000000000000", Some("text/plain")),
        ("wrong content type", "/v1/tasks/self/output?offset=4194304", Some("application/json")),
        ("no content type", "/v1/tasks/self/output?offset=4194304", None),
        ("latin1", "/v1/tasks/self/output?offset=4194304", Some("text/plain; charset=latin1")),
    ] {
        assert_eq!(post_raw(&gw, path, &tok, ct, b"x".to_vec()).await.status, 400, "{why}");
    }
    assert_eq!(scalar::<i64>(&gw.pool, "SELECT output_staged FROM task").await, 4 * MIB as i64, "nothing was stored by any refusal");
    // positive control: content-type spellings that are fine
    assert_eq!(post_raw(&gw, "/v1/tasks/self/output?offset=4194304", &tok, Some("TEXT/PLAIN;charset=UTF-8"), b"x".to_vec()).await.status, 200);
}

#[tokio::test]
async fn finish_reads_and_ignores_a_body_up_to_1_kib_and_refuses_one_over() {
    let gw = world().await;
    let id = new_job(&gw, "rep").await;
    let tok = token(&gw, "rep", id);
    assert_eq!(chunk(&gw, &tok, 0, b"report").await.status, 200);
    let over = post_raw(&gw, "/v1/tasks/self/output/finish", &tok, Some("application/json"), vec![b'x'; 1025]).await;
    assert_eq!((over.status, gateway_code(&over.body).as_str()), (413, "request_too_large"), "1 KiB + 1");
    assert_eq!(scalar::<Option<String>>(&gw.pool, "SELECT output_sha256 FROM task").await, None, "a refused finish finishes nothing");
    let ok = post_raw(&gw, "/v1/tasks/self/output/finish", &tok, Some("application/json"), vec![b'x'; 1024]).await;
    assert_eq!(ok.status, 200, "exactly 1 KiB is read and ignored: {}", ok.body);
}

#[tokio::test]
async fn over_the_operator_cap_is_413_output_too_large_and_stores_nothing() {
    let gw = world_with(|s| s.with_task_output_max_bytes(MIB as u64)).await;
    let id = new_job(&gw, "rep").await;
    let tok = token(&gw, "rep", id);
    assert_eq!(chunk(&gw, &tok, 0, &vec![b'a'; MIB - 10]).await.status, 200);
    let r = chunk(&gw, &tok, MIB - 10, &[b'b'; 11]).await;
    assert_eq!((r.status, gateway_code(&r.body).as_str()), (413, "output_too_large"));
    assert_eq!(scalar::<i64>(&gw.pool, "SELECT count(*) FROM task_output_chunk").await, 1);
    assert_eq!(chunk(&gw, &tok, MIB - 10, &[b'b'; 10]).await.status, 200, "exactly the cap is accepted (positive control)");
}

#[tokio::test]
async fn exhausted_output_permits_answer_503_with_retry_after_before_the_body_is_read_and_progress_is_unaffected() {
    let gw = world_with(|s| s.with_output_permits(0)).await;
    let id = new_job(&gw, "rep").await;
    let tok = token(&gw, "rep", id);
    for (what, r) in [("chunk", chunk(&gw, &tok, 0, b"x").await), ("finish", finish(&gw, &tok).await)] {
        assert_eq!((r.status, r.retry_after.as_deref(), gateway_code(&r.body).as_str()), (503, Some("5"), "output_busy"), "{what}");
    }
    assert_eq!(scalar::<i64>(&gw.pool, "SELECT output_staged FROM task").await, 0);
    assert_eq!(progress(&gw, &tok, r#"{"note":"still fine"}"#).await.status, 200, "progress does not take an output permit");
    // P8, BEFORE the body is read: the head announces a body that never arrives and the 503 still comes back at once. A mutation that
    // takes the permit after the read (or queues for it) leaves this waiting for the body and fails on the 5 s timeout.
    for path in ["/v1/tasks/self/output?offset=0", "/v1/tasks/self/output/finish"] {
        let raw = headers_only(&gw, path, &tok, 1000).await;
        assert!(raw.starts_with("HTTP/1.1 503") && raw.to_ascii_lowercase().contains("retry-after: 5"), "{path}: {raw}");
    }
}

#[tokio::test]
async fn two_chunks_at_the_same_offset_one_wins() {
    // P7: eight output permits so all four requests are admitted and race on the offset; with the production two, two of the four
    // would be (correctly) answered 503 output_busy before they could race.
    let gw = Arc::new(world_with(|s| s.with_output_permits(8)).await);
    let id = new_job(&gw, "rep").await;
    let tok = token(&gw, "rep", id);
    let mut handles = Vec::new();
    for i in 0..4 {
        let (gw, tok) = (gw.clone(), tok.clone());
        handles.push(tokio::spawn(async move { chunk(&gw, &tok, 0, format!("chunk-{i}").as_bytes()).await.status }));
    }
    let mut statuses = Vec::new();
    for h in handles {
        statuses.push(h.await.unwrap());
    }
    statuses.sort_unstable();
    // C9-1: one task holds ONE output permit, so the losers are 409 (offset mismatch) or 503 (output_busy, the permit still held).
    assert_eq!(statuses.iter().filter(|s| **s == 200).count(), 1, "{statuses:?}");
    assert!(statuses.iter().all(|s| [200, 409, 503].contains(s)), "{statuses:?}");
}

#[tokio::test]
async fn one_task_cannot_hold_both_output_permits() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let gw = world().await;
    let a = new_job(&gw, "rep").await;
    let b = new_job(&gw, "rep").await;
    let (ta, tb) = (token(&gw, "rep", a), token(&gw, "rep", b));
    // A's first upload is stalled mid-body: it holds A's output permit. The poller shares A's per-task key, so a poll can win the permit
    // while `held` is acquiring and `held` is then refused: check `held` after every poll and start it again if it was answered.
    let head = format!(
        "POST /v1/tasks/self/output?offset=0 HTTP/1.1\r\nhost: gateway\r\nx-kubeclaw-delegation: {ta}\r\ncontent-type: text/plain\r\ncontent-length: 100\r\n\r\nabcde"
    );
    let mut held = tokio::net::TcpStream::connect(gw.addr).await.unwrap();
    held.write_all(head.as_bytes()).await.unwrap();
    tokio::time::timeout(HANG, async {
        loop {
            let st = chunk(&gw, &ta, 7, b"y").await.status; // offset 7 never stages: 409 until `held` holds the permit, 503 once it does
            let mut buf = [0u8; 16];
            let answered = tokio::time::timeout(Duration::from_millis(1), held.read(&mut buf)).await.is_ok(); // a response or EOF
            if answered {
                held = tokio::net::TcpStream::connect(gw.addr).await.unwrap();
                held.write_all(head.as_bytes()).await.unwrap();
            } else if st == 503 {
                break; // 503 while `held` is still silent: `held` is the holder
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the stalled upload never took its permit");
    let r = chunk(&gw, &ta, 7, b"y").await;
    assert_eq!((r.status, r.retry_after.as_deref(), gateway_code(&r.body).as_str()), (503, Some("5"), "output_busy"));
    let r = finish(&gw, &ta).await;
    assert_eq!((r.status, gateway_code(&r.body).as_str()), (503, "output_busy"), "finish counts too");
    // Another Job's upload takes the second global permit and succeeds.
    assert_eq!(chunk(&gw, &tb, 0, b"fine").await.status, 200);
    drop(held);
}
