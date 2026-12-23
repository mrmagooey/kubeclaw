//! Migration 0121: the `refused` state, the two refusal resolutions, the shape CHECK, the `created`-event trigger that skips refused
//! rows, the per-principal pending index, and the store's `insert_refused_in` plus the `include_refused` list rule.

use chrono::{Duration as Dur, Utc};
use kubeclaw_store::agent_run::{self, NewRun, RunStatus, StartedBy};
use kubeclaw_store::approval_request::{self as ar, NewApproval};
use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
use serde_json::json;
use sqlx::PgPool;
use std::time::Duration;
use uuid::Uuid;

const LEASE: Duration = Duration::from_secs(60);
const DIGEST: &str = "abababababababababababababababababababababababababababababababab";
const OLD_RESOLUTIONS: [&str; 8] = [
    "channel",
    "api",
    "admin",
    "delegate",
    "timeout",
    "turn_cancelled",
    "record_failed",
    "coordinator_restart",
];
const REFUSALS: [&str; 2] = ["repeat_declined", "approval_backlog"];

struct World {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    user: Uuid,
    conv: Uuid,
}

async fn world() -> World {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "c1", "none").await;
    let user = insert_user(&pool, "alice", None, "active").await;
    let conv: Uuid = sqlx::query_scalar(
        "INSERT INTO conversation (id, channel_instance_id, conversation_ref) VALUES (gen_random_uuid(), 'c1', 'room') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    World {
        pool,
        _g: g,
        user,
        conv,
    }
}

fn req(user: Uuid, id: Uuid) -> NewApproval {
    NewApproval {
        id,
        principal: user,
        turn_id: "bg-turn".into(),
        channel_instance: "c1".into(),
        conversation_ref: "room".into(),
        tool: "mail__send".into(),
        source: json!({"kind": "agent", "profile": "general"}),
        reasons: json!([{"kind": "approval_tools"}]),
        rewritten_by: None,
        arguments_sha256: DIGEST.into(),
        rationale: None,
        expires_at: Utc::now() + Dur::minutes(30),
        required_resources: Some(vec!["tool:mail__send".into()]),
        channel_code_hash: Some("cc".repeat(32)),
        owner_subject: None,
    }
}

async fn run_for(w: &World, user: Uuid) -> Uuid {
    let t = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO task (id, source, capability, external_id, external_key, principal, channel_instance_id, \
            conversation_ref, conversation_id, origin_turn_id, description, status, deadline_at) \
         VALUES ($1, 'agent', 'general', $2, $2, $3, 'c1', 'room', $4, 't1', 'subagent', 'running', now() + interval '1 hour')",
    )
    .bind(t)
    .bind(format!("agent:{t}"))
    .bind(user)
    .bind(w.conv)
    .execute(&w.pool)
    .await
    .unwrap();
    let nr = NewRun {
        chain_depth: 0,
        started_by: StartedBy::Model,
        started_via: None,
        approval_reachable: false,
        run_depth: 0,
        parent_run_id: None,
        api_key: None,
        attachments: vec![],
        id: None,
        profile: "general".into(),
        mode: "background".into(),
        principal: user,
        conversation_id: w.conv,
        channel_instance_id: "c1".into(),
        conversation_ref: "room".into(),
        parent_turn_id: "turn-1".into(),
        parent_tool_use_id: "tu-1".into(),
        task_id: Some(t),
        status: RunStatus::Pending,
        profile_snapshot: json!({"name": "general"}),
        effective_tools: json!(["echo"]),
        model: None,
        task_text: "look into it".into(),
    };
    agent_run::insert(&w.pool, &nr, Uuid::new_v4(), LEASE, None)
        .await
        .unwrap()
}

async fn insert_refused(w: &World, run: Uuid, resolution: &str) -> Uuid {
    let id = Uuid::new_v4();
    let mut conn = w.pool.acquire().await.unwrap();
    ar::insert_refused_in(&mut conn, &req(w.user, id), run, resolution)
        .await
        .unwrap();
    id
}

async fn insert_parked_pending(w: &World, run: Uuid) -> Uuid {
    let id = Uuid::new_v4();
    let mut conn = w.pool.acquire().await.unwrap();
    ar::insert_in(&mut conn, &req(w.user, id), Some(run), true, None)
        .await
        .unwrap();
    id
}

async fn insert_denied(w: &World, run: Uuid) -> Uuid {
    let id = insert_parked_pending(w, run).await;
    assert!(ar::resolve_row(&w.pool, id, "denied", "api").await.unwrap());
    id
}

async fn events(pool: &PgPool, id: Uuid) -> Vec<String> {
    sqlx::query_scalar("SELECT kind FROM approval_event WHERE approval_id = $1 ORDER BY id")
        .bind(id)
        .fetch_all(pool)
        .await
        .unwrap()
}

/// Raw insert of a row with chosen state / resolution / parked / decided_at, to probe the CHECKs.
async fn raw(
    w: &World,
    run: Uuid,
    state: &str,
    resolution: Option<&str>,
    parked: bool,
    decided: bool,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO approval_request (id, principal, turn_id, channel_instance, conversation_ref, tool, source, reasons, \
         arguments_sha256, expires_at, agent_run_id, parked, state, resolution, decided_at) \
         VALUES ($1, $2, 'bg-turn', 'c1', 'room', 'mail__send', '{}'::jsonb, '[]'::jsonb, $3, now() + interval '1 hour', $4, $5, $6, $7, \
                 CASE WHEN $8 THEN now() END)",
    )
    .bind(Uuid::new_v4())
    .bind(w.user)
    .bind(DIGEST)
    .bind(run)
    .bind(parked)
    .bind(state)
    .bind(resolution)
    .bind(decided)
    .execute(&w.pool)
    .await
    .map(|_| ())
}

fn normalised(def: &str) -> String {
    def.to_lowercase()
        .replace(['(', ')'], " ")
        .replace("::text", "")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

#[tokio::test]
async fn constraint_names_and_lists() {
    let w = world().await;
    for name in [
        "approval_request_state_check",
        "approval_request_resolution_check",
        "approval_request_refused_shape",
    ] {
        let n: i64 = sqlx::query_scalar("SELECT count(*) FROM pg_constraint WHERE conname = $1 AND conrelid = 'approval_request'::regclass")
            .bind(name)
            .fetch_one(&w.pool)
            .await
            .unwrap();
        assert_eq!(n, 1, "{name}");
    }
    let def: String = sqlx::query_scalar(
        "SELECT pg_get_indexdef('approval_request_parked_pending_principal_idx'::regclass)",
    )
    .fetch_one(&w.pool)
    .await
    .unwrap();
    let n = normalised(&def);
    assert!(
        n.contains("on public.approval_request using btree principal"),
        "{n}"
    );
    assert!(n.ends_with("where parked and state = 'pending'"), "{n}");
    // eight old resolutions plus two refusals: ten in all.
    assert_eq!(OLD_RESOLUTIONS.len() + REFUSALS.len(), 10);
    let clause: String = sqlx::query_scalar("SELECT pg_get_constraintdef(oid) FROM pg_constraint WHERE conname = 'approval_request_resolution_check'")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    for r in OLD_RESOLUTIONS.iter().chain(REFUSALS.iter()) {
        assert!(clause.contains(&format!("'{r}'")), "{r} in {clause}");
    }
    assert_eq!(clause.matches("::text").count(), 10, "{clause}");
}

#[tokio::test]
async fn new_checks_accept_and_refuse_the_right_rows() {
    let w = world().await;
    let run = run_for(&w, w.user).await;
    for r in REFUSALS {
        raw(&w, run, "refused", Some(r), true, true).await.unwrap();
    }
    for (what, state, res, parked, decided) in [
        ("refused, no resolution", "refused", None, true, true),
        (
            "refused, no decided_at",
            "refused",
            Some("repeat_declined"),
            true,
            false,
        ),
        ("refused, timeout", "refused", Some("timeout"), true, true),
        (
            "refused, not parked",
            "refused",
            Some("approval_backlog"),
            false,
            true,
        ),
        (
            "pending with a refusal resolution",
            "pending",
            Some("approval_backlog"),
            true,
            false,
        ),
        (
            "denied with a refusal resolution",
            "denied",
            Some("repeat_declined"),
            true,
            true,
        ),
    ] {
        let e = raw(&w, run, state, res, parked, decided)
            .await
            .expect_err(what);
        let code = e
            .as_database_error()
            .and_then(|d| d.code().map(|c| c.to_string()));
        assert_eq!(code.as_deref(), Some("23514"), "{what}: {e}");
    }
    for r in OLD_RESOLUTIONS {
        raw(&w, run, "denied", Some(r), true, true)
            .await
            .unwrap_or_else(|e| panic!("{r}: {e}"));
    }
}

#[tokio::test]
async fn a_refused_insert_writes_no_created_event_and_a_pending_insert_still_does() {
    let w = world().await;
    let run = run_for(&w, w.user).await;
    let refused = insert_refused(&w, run, "approval_backlog").await;
    assert!(events(&w.pool, refused).await.is_empty());
    let total: i64 = sqlx::query_scalar("SELECT count(*) FROM approval_event")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(total, 0);

    let pending = insert_parked_pending(&w, run).await;
    assert_eq!(events(&w.pool, pending).await, vec!["created"]);
    assert!(ar::resolve_row(&w.pool, pending, "denied", "api")
        .await
        .unwrap());
    assert_eq!(events(&w.pool, pending).await, vec!["created", "resolved"]);
}

async fn three(w: &World) -> (Uuid, Uuid, Uuid) {
    let run = run_for(w, w.user).await;
    let denied = insert_denied(w, run).await;
    let pending = insert_parked_pending(w, run).await;
    let refused = insert_refused(w, run, "repeat_declined").await;
    (pending, denied, refused)
}

#[tokio::test]
async fn list_page_include_refused_both_ways() {
    let w = world().await;
    let (pending, denied, refused) = three(&w).await;
    let ids = |rows: Vec<ar::ApprovalRow>| {
        let mut v: Vec<Uuid> = rows.into_iter().map(|r| r.id).collect();
        v.sort();
        v
    };
    let sorted = |mut v: Vec<Uuid>| {
        v.sort();
        v
    };
    let p = Some(w.user);
    assert_eq!(
        ids(ar::list_page(&w.pool, p, None, None, 50, false)
            .await
            .unwrap()),
        sorted(vec![pending, denied])
    );
    assert_eq!(
        ids(ar::list_page(&w.pool, p, None, None, 50, true)
            .await
            .unwrap()),
        sorted(vec![pending, denied, refused])
    );
    assert_eq!(
        ids(ar::list_page(&w.pool, p, Some("refused"), None, 50, true)
            .await
            .unwrap()),
        vec![refused]
    );
    assert!(ar::list_page(&w.pool, p, Some("refused"), None, 50, false)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn list_page_for_include_refused_both_ways() {
    let w = world().await;
    let (pending, denied, refused) = three(&w).await;
    let ids = |rows: Vec<ar::ApprovalRow>| {
        let mut v: Vec<Uuid> = rows.into_iter().map(|r| r.id).collect();
        v.sort();
        v
    };
    let sorted = |mut v: Vec<Uuid>| {
        v.sort();
        v
    };
    let who = [w.user];
    assert_eq!(
        ids(ar::list_page_for(&w.pool, &who, None, None, 50, false)
            .await
            .unwrap()),
        sorted(vec![pending, denied])
    );
    assert_eq!(
        ids(ar::list_page_for(&w.pool, &who, None, None, 50, true)
            .await
            .unwrap()),
        sorted(vec![pending, denied, refused])
    );
    assert_eq!(
        ids(
            ar::list_page_for(&w.pool, &who, Some("refused"), None, 50, true)
                .await
                .unwrap()
        ),
        vec![refused]
    );
    assert!(
        ar::list_page_for(&w.pool, &who, Some("refused"), None, 50, false)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn get_and_get_many_return_a_refused_row() {
    let w = world().await;
    let (_, _, refused) = three(&w).await;
    let row = ar::get(&w.pool, refused).await.unwrap().expect("get");
    assert_eq!(row.state, "refused");
    assert_eq!(row.resolution.as_deref(), Some("repeat_declined"));
    let many = ar::get_many(&w.pool, &[refused]).await.unwrap();
    assert_eq!(many.len(), 1);
    assert_eq!(many[0].state, "refused");
}

#[tokio::test]
async fn pending_lists_never_return_it() {
    let w = world().await;
    let (pending, _, refused) = three(&w).await;
    let only_pending = |v: Vec<Uuid>| {
        assert_eq!(v, vec![pending]);
        assert!(!v.contains(&refused));
    };
    only_pending(
        ar::list_parked_pending(&w.pool, w.user)
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.row.id)
            .collect(),
    );
    only_pending(
        ar::list_parked_pending_for(&w.pool, &[w.user])
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.row.id)
            .collect(),
    );
    only_pending(
        ar::list_parked_pending_any(&w.pool, None)
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.row.id)
            .collect(),
    );
    only_pending(
        ar::pending_page(&w.pool, None, None, 50)
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.id)
            .collect(),
    );
    only_pending(
        ar::pending_page(&w.pool, Some(w.user), None, 50)
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.id)
            .collect(),
    );
    only_pending(
        ar::pending_page_in(&w.pool, Some(&[w.user]), None, 50)
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.id)
            .collect(),
    );
    only_pending(
        ar::pending_page_in(&w.pool, None, None, 50)
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.id)
            .collect(),
    );
}

#[tokio::test]
async fn prune_resolved_older_than_deletes_an_old_refused_row() {
    let w = world().await;
    let run = run_for(&w, w.user).await;
    let refused = insert_refused(&w, run, "approval_backlog").await;
    let fresh = insert_refused(&w, run, "approval_backlog").await;
    sqlx::query("UPDATE approval_request SET decided_at = now() - interval '2 days' WHERE id = $1")
        .bind(refused)
        .execute(&w.pool)
        .await
        .unwrap();
    let n = ar::prune_resolved_older_than(&w.pool, Duration::from_secs(86400))
        .await
        .unwrap();
    assert_eq!(n, 1);
    assert!(ar::get(&w.pool, refused).await.unwrap().is_none());
    assert!(ar::get(&w.pool, fresh).await.unwrap().is_some());
}
