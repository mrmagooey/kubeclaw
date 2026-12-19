//! `GET /admin/turns` and `POST /admin/turns/:turn_id/cancel` (G5a spec §9).
mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{http_login, shared_log_buf, spawn_admin_server_with_turns};
use kubeclaw_coordinator::turn::control::{
    Admission, Canceller, Denied, Entered, Owner, SlotGuard, SlotKey, TurnControl, Waiter,
};
use kubeclaw_store::seed_admin;
use kubeclaw_store::PrincipalId;
use kubeclaw_test_support::fixtures::{grant_role_verb, insert_local_user, insert_user};
use serde_json::Value;

fn adm(id: &str, who: PrincipalId) -> Admission {
    Admission {
        turn_id: id.to_string(),
        owner: Owner::new(who, ""),
        idempotency_key: None,
    }
}

fn running(c: &Arc<TurnControl>, key: &SlotKey, id: &str, who: PrincipalId) -> SlotGuard {
    match c.enter(key.clone(), adm(id, who)) {
        Entered::Running(g) => g,
        _ => panic!("expected an idle key"),
    }
}

fn queued(c: &Arc<TurnControl>, key: &SlotKey, id: &str, who: PrincipalId) -> Waiter {
    match c.enter(key.clone(), adm(id, who)) {
        Entered::Queued(w) => w,
        _ => panic!("expected a busy key"),
    }
}

#[tokio::test]
async fn admin_turns_require_their_own_grant() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let quota_admin = insert_local_user(&pool, "quota-admin", "pw-quota-admin").await;
    grant_role_verb(
        &pool,
        "user",
        &quota_admin.to_string(),
        "admin",
        "admin:quota",
    )
    .await;
    let turn_admin = insert_local_user(&pool, "turn-admin", "pw-turn-admin").await;
    grant_role_verb(
        &pool,
        "user",
        &turn_admin.to_string(),
        "admin",
        "admin:turns",
    )
    .await;
    seed_admin(&pool, "root", "pw-root-admin-1").await.unwrap();
    let addr = spawn_admin_server_with_turns(pool.clone(), Arc::new(TurnControl::default())).await;
    let c = reqwest::Client::new();
    let url = format!("http://{addr}/admin/turns");
    let one = uuid::Uuid::new_v4();

    assert_eq!(c.get(&url).send().await.unwrap().status(), 401);
    let t = http_login(addr, "quota-admin", "pw-quota-admin").await;
    assert_eq!(
        c.get(&url).bearer_auth(&t).send().await.unwrap().status(),
        403
    );
    assert_eq!(
        c.post(format!("{url}/{one}/cancel"))
            .bearer_auth(&t)
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    // Positive controls: the dedicated grant and the bootstrap admin's `admin:*`.
    let t = http_login(addr, "turn-admin", "pw-turn-admin").await;
    assert_eq!(
        c.get(&url).bearer_auth(&t).send().await.unwrap().status(),
        200
    );
    let t = http_login(addr, "root", "pw-root-admin-1").await;
    assert_eq!(
        c.get(&url).bearer_auth(&t).send().await.unwrap().status(),
        200
    );
}

#[tokio::test]
async fn list_shows_running_then_queued_with_usernames_and_is_empty_when_idle() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice", None, "active").await;
    let bob = insert_user(&pool, "bob", None, "active").await;
    seed_admin(&pool, "root", "pw-root-admin-1").await.unwrap();
    let turns = Arc::new(TurnControl::default());
    let addr = spawn_admin_server_with_turns(pool.clone(), turns.clone()).await;
    let t = http_login(addr, "root", "pw-root-admin-1").await;
    let c = reqwest::Client::new();
    let list = || {
        let req = c.get(format!("http://{addr}/admin/turns")).bearer_auth(&t);
        async move { req.send().await.unwrap().json::<Value>().await.unwrap() }
    };

    assert_eq!(
        list().await["items"].as_array().unwrap().len(),
        0,
        "idle: an empty list"
    );

    let key = SlotKey::new("chan-a", "conv-1");
    let _run = running(&turns, &key, "t-run", PrincipalId(alice));
    let _wait = queued(&turns, &key, "t-wait", PrincipalId(bob));
    let body = list().await;
    let rows = body["items"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["id"], "t-run");
    assert_eq!(rows[0]["status"], "running");
    assert_eq!(rows[0]["user"]["username"], "alice");
    assert_eq!(rows[0]["user"]["id"], alice.to_string());
    assert_eq!(rows[0]["channel_instance"], "chan-a");
    assert_eq!(rows[0]["conversation_ref"], "conv-1");
    assert_eq!(rows[0]["cancelling"], false);
    assert!(rows[0]["started_at"].is_string());
    assert_eq!(rows[1]["id"], "t-wait");
    assert_eq!(rows[1]["status"], "queued");
    assert_eq!(rows[1]["user"]["username"], "bob");
    assert!(rows[1]["started_at"].is_null());
    assert!(rows[1]["created_at"].is_string());
}

#[tokio::test]
async fn delete_cancels_a_running_turn_a_queued_turn_reports_repeats_and_rejects_bad_ids() {
    let buf = shared_log_buf();
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice", None, "active").await;
    let root = seed_admin(&pool, "root", "pw-root-admin-1").await.unwrap();
    let turns = Arc::new(TurnControl::default());
    let addr = spawn_admin_server_with_turns(pool.clone(), turns.clone()).await;
    let t = http_login(addr, "root", "pw-root-admin-1").await;
    let c = reqwest::Client::new();
    let del = |id: String| {
        let req = c
            .post(format!("http://{addr}/admin/turns/{id}/cancel"))
            .bearer_auth(&t);
        async move { req.send().await.unwrap() }
    };
    let run_id = uuid::Uuid::new_v4().to_string();
    let wait_id = uuid::Uuid::new_v4().to_string();
    let key = SlotKey::new("chan-a", "conv-1");
    let run = running(&turns, &key, &run_id, PrincipalId(alice));
    let wait = queued(&turns, &key, &wait_id, PrincipalId(alice));
    let token = turns
        .running_token(&run_id)
        .expect("a running turn has a token");

    // Running: the token fires; repeating reports `already_cancelling`.
    let first = del(run_id.clone()).await;
    assert_eq!(first.status(), 202);
    let first: Value = first.json().await.unwrap();
    assert_eq!(
        (
            first["id"].as_str(),
            first["status"].as_str(),
            first["cancelling"].as_bool()
        ),
        (Some(run_id.as_str()), Some("running"), Some(true))
    );
    assert!(token.is_cancelled());
    let again = del(run_id.clone()).await;
    assert_eq!(again.status(), 200);
    assert_eq!(again.json::<Value>().await.unwrap()["cancelling"], true);

    // Queued: removed, and its waiter is told it was cancelled by an ADMIN.
    let q = del(wait_id.clone()).await;
    assert_eq!(q.status(), 202);
    assert_eq!(q.json::<Value>().await.unwrap()["status"], "queued");
    match tokio::time::timeout(Duration::from_secs(5), wait.wait())
        .await
        .unwrap()
    {
        Err(Denied::Cancelled(Canceller::Admin(p))) => assert_eq!(p, root),
        other => panic!("expected an admin cancel, got {other:?}"),
    }
    drop(run);

    // Unknown (a well-formed id): 404 JSON. Malformed: 400 with the fixed text.
    let unknown = del(uuid::Uuid::new_v4().to_string()).await;
    assert_eq!(unknown.status(), 404);
    assert_eq!(common::admin_error(unknown).await["code"], "not_found");
    let bad = del("nope".to_string()).await;
    assert_eq!(bad.status(), 400);
    assert_eq!(
        common::admin_error_message(bad).await,
        "a path parameter is not a valid value"
    );

    // The audit line names the operator and the turn.
    let log = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
    assert!(
        log.lines().any(|l| l.contains("admin turn cancel")
            && l.contains(&root.0.to_string())
            && l.contains(&run_id)),
        "the admin cancel line must name the operator and the turn: {log}"
    );
}

/// A real `run_turn` driven through the admin DELETE: the operator's cancel ends it `turn_cancelled`
/// and writes the `admin` audit row naming the operator (the route-level test above only proves the
/// token fires).
#[tokio::test]
async fn deleting_a_running_turn_ends_it_turn_cancelled_with_an_admin_audit_row() {
    use kubeclaw_coordinator::turn::{run_turn, TURN_CANCELLED_CODE};
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let alice = common::insert_user(&pool, "alice").await;
    common::insert_channel(&pool, "chan-adm").await;
    let root = seed_admin(&pool, "root", "pw-root-admin-1").await.unwrap();
    let turns = Arc::new(TurnControl::default());
    let addr = spawn_admin_server_with_turns(pool.clone(), turns.clone()).await;

    let sink = Arc::new(common::RecordingSink::default());
    let (llm, mut started, _never_released) = common::gated();
    let mut deps = common::test_deps(pool.clone());
    deps.llm = llm;
    deps.outbound = sink.clone();
    deps.turn_control = turns.clone();
    let deps = Arc::new(deps);
    let ctx = common::turn_ctx(&pool, alice, "chan-adm", "conv-a").await;
    let turn_id = ctx.turn_id.0.clone();
    let guard = running(&turns, &SlotKey::new("chan-adm", "conv-a"), &turn_id, alice);
    let d = deps.clone();
    let run = tokio::spawn(async move {
        let _slot = guard;
        run_turn(&d, ctx, Some("go".into()), vec![]).await
    });
    tokio::time::timeout(Duration::from_secs(10), started.recv())
        .await
        .expect("the turn never reached the LLM")
        .expect("gate open");

    let t = http_login(addr, "root", "pw-root-admin-1").await;
    let resp = reqwest::Client::new()
        .post(format!("http://{addr}/admin/turns/{turn_id}/cancel"))
        .bearer_auth(&t)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 202);
    tokio::time::timeout(Duration::from_secs(30), run)
        .await
        .expect("hang guard")
        .unwrap()
        .unwrap();

    let ends = sink.ends();
    assert_eq!(ends.len(), 1, "exactly one End");
    assert_eq!(ends[0].code.as_deref(), Some(TURN_CANCELLED_CODE));
    let audit = |id: String| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM authz_audit WHERE resource = $1 AND verb = 'admin' AND principal = $2",
            )
            .bind(format!("turn:{id}"))
            .bind(root.0)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    assert_eq!(
        audit(turn_id.clone()).await,
        1,
        "the audit row names the operator"
    );

    // Positive control: a turn nobody deletes ends normally and writes no cancel audit row.
    let sink2 = Arc::new(common::RecordingSink::default());
    let mut deps2 = common::test_deps(pool.clone());
    deps2.outbound = sink2.clone();
    deps2.turn_control = turns.clone();
    let ctx2 = common::turn_ctx(&pool, alice, "chan-adm", "conv-b").await;
    let id2 = ctx2.turn_id.0.clone();
    let g2 = running(&turns, &SlotKey::new("chan-adm", "conv-b"), &id2, alice);
    run_turn(&deps2, ctx2, Some("hi".into()), vec![])
        .await
        .unwrap();
    drop(g2);
    assert!(sink2.last_end().code.is_none() && sink2.last_end().error.is_none());
    assert_eq!(audit(id2).await, 0);
}

#[tokio::test]
async fn single_mode_lists_only_this_coordinators_turns_and_never_reads_turn_rows() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice", None, "active").await;
    seed_admin(&pool, "root", "pw-root-admin-1").await.unwrap();
    // An unfinished row of another process (a durable single-mode row, or a leftover): the single-mode list is the in-memory table.
    kubeclaw_test_support::fixtures::insert_channel(&pool, "chan-x", "none").await;
    let foreign = uuid::Uuid::new_v4();
    let mut conn = pool.acquire().await.unwrap();
    kubeclaw_store::turn::insert_running(
        &mut conn,
        &kubeclaw_store::turn::NewTurn {
            id: foreign,
            kind: kubeclaw_store::turn::TurnKind::Inbound,
            channel_instance_id: "chan-x".into(),
            conversation_ref: "conv-x".into(),
            principal_id: alice,
            conversation_id: None,
            source_ref: None,
            payload: None,
            owner: uuid::Uuid::new_v4(),
            lease: Duration::from_secs(60),
            resume: None,
            admitted_by: None,
            owner_subject: None,
        },
    )
    .await
    .unwrap();
    drop(conn);
    let turns = Arc::new(TurnControl::default());
    let addr = spawn_admin_server_with_turns(pool.clone(), turns.clone()).await;
    let t = http_login(addr, "root", "pw-root-admin-1").await;
    let c = reqwest::Client::new();
    let key = SlotKey::new("chan-a", "conv-1");
    let local = uuid::Uuid::new_v4().to_string();
    let _run = running(&turns, &key, &local, PrincipalId(alice));
    let body: Value = c
        .get(format!("http://{addr}/admin/turns"))
        .bearer_auth(&t)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let ids: Vec<&str> = body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec![local.as_str()], "{body}");
    let one = c
        .get(format!("http://{addr}/admin/turns/{foreign}"))
        .bearer_auth(&t)
        .send()
        .await
        .unwrap();
    assert_eq!(
        one.status(),
        404,
        "a row this coordinator does not hold is not one of its live turns"
    );
}
