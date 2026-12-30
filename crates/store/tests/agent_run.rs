//! Migration 0072 `agent_run` and `kubeclaw_store::agent_run` (docs/specs/2026-11-21-v2-subagents.md 4.7).

use kubeclaw_store::agent_run::{self, Appended, Compacted, NewRun, RunCounts, RunFilter, RunRow, RunStatus, StartedBy};
use serde_json::{json, Value};
use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
use sqlx::PgPool;
use uuid::Uuid;

const OWNER: Uuid = Uuid::from_u128(0x6b63_6c65_6173_6500_0000_0000_0000_0001);
const LEASE: std::time::Duration = std::time::Duration::from_secs(60);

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
        "INSERT INTO conversation (id, channel_instance_id, conversation_ref) \
         VALUES (gen_random_uuid(), 'c1', 'room') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    World { pool, _g: g, user, conv }
}

/// A task row with `source = 'agent'` (migration 0072 widens the CHECK), raw SQL because `create_task`'s agent arm is
/// a later task's.
async fn agent_task(w: &World, status: &str) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO task (id, source, capability, external_id, external_key, principal, channel_instance_id, \
            conversation_ref, conversation_id, origin_turn_id, description, status, deadline_at) \
         VALUES ($1, 'agent', 'general', $2, $2, $3, 'c1', 'room', $4, 't1', 'subagent', 'running', now() + interval '1 hour')",
    )
    .bind(id)
    .bind(format!("agent:{id}"))
    .bind(w.user)
    .bind(w.conv)
    .execute(&w.pool)
    .await
    .unwrap();
    if status != "running" {
        assert_eq!(status, "cancelled");
        sqlx::query("UPDATE task SET status = 'cancelled', ended_at = now(), cancelled_by = 'test' WHERE id = $1")
            .bind(id)
            .execute(&w.pool)
            .await
            .unwrap();
    }
    id
}

fn new_run(w: &World, status: RunStatus, task: Option<Uuid>) -> NewRun {
    NewRun {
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
        mode: if status == RunStatus::Pending { "background" } else { "foreground" }.into(),
        principal: w.user,
        conversation_id: w.conv,
        channel_instance_id: "c1".into(),
        conversation_ref: "room".into(),
        parent_turn_id: "turn-1".into(),
        parent_tool_use_id: "tu-1".into(),
        task_id: task,
        status,
        profile_snapshot: serde_json::json!({"name": "general"}),
        effective_tools: serde_json::json!(["echo"]),
        model: None,
        task_text: "look into it".into(),
    }
}

#[tokio::test]
async fn claim_pending_moves_to_running_once() {
    let w = world().await;
    let task = agent_task(&w, "running").await;
    let id = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Pending, Some(task)), OWNER, LEASE, None).await.unwrap();
    let row = agent_run::get(&w.pool, id).await.unwrap().unwrap();
    assert_eq!((row.status.as_str(), row.started_at.is_none()), ("pending", true));

    let (a, b) = tokio::join!(agent_run::claim_pending(&w.pool, 10, OWNER, LEASE), agent_run::claim_pending(&w.pool, 10, OWNER, LEASE));
    let (a, b) = (a.unwrap(), b.unwrap());
    assert_eq!(a.len() + b.len(), 1, "two concurrent claims yield exactly one row in total");
    let claimed = a.into_iter().chain(b).next().unwrap();
    assert_eq!((claimed.id, claimed.status.as_str()), (id, "running"));
    assert!(claimed.started_at.is_some());
    assert!(agent_run::claim_pending(&w.pool, 10, OWNER, LEASE).await.unwrap().is_empty(), "a running row is not claimed again");
}

#[tokio::test]
async fn unclaim_moves_only_the_matching_owner_execution_running_row() {
    let w = world().await;
    let task = agent_task(&w, "running").await;
    let id = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Pending, Some(task)), OWNER, LEASE, None).await.unwrap();
    let other = Uuid::from_u128(0x6b63_6c65_6173_6500_0000_0000_0000_0002);
    // A pending row is not running: nothing to hand back.
    assert!(!agent_run::unclaim(&w.pool, id, OWNER, 0).await.unwrap());
    let claimed = agent_run::claim_pending(&w.pool, 10, OWNER, LEASE).await.unwrap().remove(0);
    // A foreign owner and another execution move nothing.
    assert!(!agent_run::unclaim(&w.pool, id, other, claimed.execution).await.unwrap());
    assert!(!agent_run::unclaim(&w.pool, id, OWNER, claimed.execution + 1).await.unwrap());
    assert_eq!(agent_run::get(&w.pool, id).await.unwrap().unwrap().status, "running");
    // The matching owner and execution hand it back, with no owner and no lease.
    assert!(agent_run::unclaim(&w.pool, id, OWNER, claimed.execution).await.unwrap());
    let back = agent_run::get(&w.pool, id).await.unwrap().unwrap();
    assert_eq!((back.status.as_str(), back.owner_instance, back.lease_until), ("pending", None, None));
    assert!(!agent_run::unclaim(&w.pool, id, OWNER, claimed.execution).await.unwrap(), "twice is a no-op");
    // The next pass takes it.
    assert_eq!(agent_run::claim_pending(&w.pool, 10, OWNER, LEASE).await.unwrap().len(), 1);
    // An ended row is never revived.
    assert!(agent_run::finish_pooled(&w.pool, id, OWNER, claimed.execution, RunStatus::Completed, &RunCounts::default(), "x").await.unwrap());
    assert!(!agent_run::unclaim(&w.pool, id, OWNER, claimed.execution).await.unwrap());
}

#[tokio::test]
async fn claim_pending_excluding_skips_the_excluded_rows_only() {
    let w = world().await;
    let (t1, t2) = (agent_task(&w, "running").await, agent_task(&w, "running").await);
    let excluded = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Pending, Some(t1)), OWNER, LEASE, None).await.unwrap();
    let taken = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Pending, Some(t2)), OWNER, LEASE, None).await.unwrap();
    let got = agent_run::claim_pending_excluding(&w.pool, 10, OWNER, LEASE, &[excluded]).await.unwrap();
    assert_eq!(got.iter().map(|r| r.id).collect::<Vec<_>>(), vec![taken]);
    assert_eq!(agent_run::get(&w.pool, excluded).await.unwrap().unwrap().status, "pending");
    // An empty list excludes nothing.
    let got = agent_run::claim_pending_excluding(&w.pool, 10, OWNER, LEASE, &[]).await.unwrap();
    assert_eq!(got.iter().map(|r| r.id).collect::<Vec<_>>(), vec![excluded]);
}

#[tokio::test]
async fn claim_skips_rows_whose_task_is_not_running() {
    let w = world().await;
    let done = agent_task(&w, "cancelled").await;
    let live = agent_task(&w, "running").await;
    let skipped = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Pending, Some(done)), OWNER, LEASE, None).await.unwrap();
    let taken = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Pending, Some(live)), OWNER, LEASE, None).await.unwrap();
    let got = agent_run::claim_pending(&w.pool, 10, OWNER, LEASE).await.unwrap();
    assert_eq!(got.iter().map(|r| r.id).collect::<Vec<_>>(), vec![taken]);
    assert_eq!(agent_run::get(&w.pool, skipped).await.unwrap().unwrap().status, "pending");
    // The limit is honoured too.
    let t2 = agent_task(&w, "running").await;
    let t3 = agent_task(&w, "running").await;
    agent_run::insert(&w.pool, &new_run(&w, RunStatus::Pending, Some(t2)), OWNER, LEASE, None).await.unwrap();
    agent_run::insert(&w.pool, &new_run(&w, RunStatus::Pending, Some(t3)), OWNER, LEASE, None).await.unwrap();
    assert_eq!(agent_run::claim_pending(&w.pool, 1, OWNER, LEASE).await.unwrap().len(), 1);
}

#[tokio::test]
async fn finish_only_from_running() {
    let w = world().await;
    let id = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Running, None), OWNER, LEASE, None).await.unwrap();
    let counts = RunCounts { iterations: 3, tool_calls: 5, model_calls: 4, input_tokens: 100, output_tokens: 50 };
    let long = "x".repeat(3000);
    assert!(agent_run::finish_pooled(&w.pool, id, OWNER, 0, RunStatus::Completed, &counts, &long).await.unwrap());
    let row = agent_run::get(&w.pool, id).await.unwrap().unwrap();
    assert_eq!((row.status.as_str(), row.iterations, row.tool_calls, row.model_calls), ("completed", 3, 5, 4));
    assert_eq!((row.input_tokens, row.output_tokens, row.result_preview.chars().count()), (100, 50, 2000));
    assert!(row.ended_at.is_some());
    // A finished run is never revived or re-finished.
    assert!(!agent_run::finish_pooled(&w.pool, id, OWNER, 0, RunStatus::Failed, &RunCounts::default(), "late").await.unwrap());
    assert_eq!(agent_run::get(&w.pool, id).await.unwrap().unwrap().status, "completed");
    // finish with a non-terminal status is a programming error.
    let q = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Running, None), OWNER, LEASE, None).await.unwrap();
    assert!(agent_run::finish_pooled(&w.pool, q, OWNER, 0, RunStatus::Running, &RunCounts::default(), "").await.is_err());
}

#[tokio::test]
async fn deleting_the_conversation_deletes_its_runs() {
    let w = world().await;
    let id = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Running, None), OWNER, LEASE, None).await.unwrap();
    // The audit row names the run but is not a foreign key: it must survive the run.
    sqlx::query("INSERT INTO authz_audit (principal, verb, resource, verdict, reason, agent_run_id, created_at) VALUES ($1, 'invoke', 'tool:echo', 'allow', 'r', $2, now())")
        .bind(w.user).bind(id).execute(&w.pool).await.unwrap();
    sqlx::query("DELETE FROM conversation WHERE id = $1").bind(w.conv).execute(&w.pool).await.unwrap();
    assert!(agent_run::get(&w.pool, id).await.unwrap().is_none());
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE agent_run_id = $1")
        .bind(id).fetch_one(&w.pool).await.unwrap();
    assert_eq!(n, 1, "audit lineage outlives the run");
}

#[tokio::test]
async fn list_page_is_keyset_newest_first_and_filters() {
    let w = world().await;
    let bob = insert_user(&w.pool, "bob", None, "active").await;
    let mut ids = Vec::new();
    for _ in 0..3 {
        ids.push(agent_run::insert(&w.pool, &new_run(&w, RunStatus::Running, None), OWNER, LEASE, None).await.unwrap());
    }
    let mut other = new_run(&w, RunStatus::Running, None);
    other.principal = bob;
    other.conversation_id = sqlx::query_scalar(
        "INSERT INTO conversation (id, channel_instance_id, conversation_ref) VALUES (gen_random_uuid(), 'c1', 'r2') RETURNING id",
    ).fetch_one(&w.pool).await.unwrap();
    agent_run::insert(&w.pool, &other, OWNER, LEASE, None).await.unwrap();

    let all = RunFilter::default();
    let p1 = agent_run::list_page(&w.pool, &all, None, 2).await.unwrap();
    assert_eq!(p1.len(), 2);
    let last = p1.last().unwrap();
    let p2 = agent_run::list_page(&w.pool, &all, Some((last.created_at, last.id)), 10).await.unwrap();
    assert_eq!(p2.len(), 2, "four rows in total, no overlap");
    assert!(p1.iter().all(|a| p2.iter().all(|b| a.id != b.id)));
    let mine = RunFilter { principal: Some(w.user), ..Default::default() };
    assert_eq!(agent_run::list_page(&w.pool, &mine, None, 10).await.unwrap().len(), 3);
    let by_conv = RunFilter { conversation_id: Some(other.conversation_id), ..Default::default() };
    assert_eq!(agent_run::list_page(&w.pool, &by_conv, None, 10).await.unwrap().len(), 1);
    let by_status = RunFilter { status: Some(RunStatus::Failed), ..Default::default() };
    assert!(agent_run::list_page(&w.pool, &by_status, None, 10).await.unwrap().is_empty());
}

#[tokio::test]
async fn insert_refuses_a_pending_run_without_a_task() {
    let w = world().await;
    let err = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Pending, None), OWNER, LEASE, None).await.unwrap_err();
    assert!(err.to_string().contains("needs a task_id"), "{err}");
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM agent_run").fetch_one(&w.pool).await.unwrap();
    assert_eq!(n, 0);
    let task = agent_task(&w, "running").await;
    assert!(agent_run::insert(&w.pool, &new_run(&w, RunStatus::Pending, Some(task)), OWNER, LEASE, None).await.is_ok());
}

#[tokio::test]
async fn finish_pending_of_ended_tasks_closes_only_runs_that_can_never_start() {
    let w = world().await;
    let live = agent_task(&w, "running").await;
    let cancelled = agent_task(&w, "cancelled").await;
    let timed = agent_task(&w, "running").await;
    sqlx::query("UPDATE task SET status = 'timed_out', ended_at = now(), delivery_status = 'pending', next_attempt_at = now() WHERE id = $1")
        .bind(timed)
        .execute(&w.pool)
        .await
        .unwrap();
    let erased = agent_task(&w, "running").await;
    let p_live = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Pending, Some(live)), OWNER, LEASE, None).await.unwrap();
    let p_cancelled = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Pending, Some(cancelled)), OWNER, LEASE, None).await.unwrap();
    let p_timed = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Pending, Some(timed)), OWNER, LEASE, None).await.unwrap();
    let p_erased = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Pending, Some(erased)), OWNER, LEASE, None).await.unwrap();
    let running = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Running, None), OWNER, LEASE, None).await.unwrap();
    // Erasing the task row sets the run's task_id to NULL (ON DELETE SET NULL): it can never be claimed.
    sqlx::query("DELETE FROM task WHERE id = $1").bind(erased).execute(&w.pool).await.unwrap();

    let moved = agent_run::finish_pending_of_ended_tasks(&w.pool).await.unwrap();
    let mut got: Vec<(Uuid, String)> = moved.iter().map(|r| (r.id, r.status.clone())).collect();
    got.sort();
    let mut want = vec![
        (p_cancelled, "cancelled".to_string()),
        (p_timed, "timed_out".to_string()),
        (p_erased, "cancelled".to_string()),
    ];
    want.sort();
    assert_eq!(got, want, "a pending run whose task ended (or is gone) is closed, timed_out when its task timed out");
    let status = |id: Uuid| {
        let pool = w.pool.clone();
        async move { agent_run::get(&pool, id).await.unwrap().unwrap().status }
    };
    assert_eq!(status(p_live).await, "pending", "twin: a pending run whose task still runs is left for the claim");
    assert_eq!(status(running).await, "running", "a running run is not this function's business");
    assert!(agent_run::get(&w.pool, p_cancelled).await.unwrap().unwrap().ended_at.is_some());
    assert!(agent_run::finish_pending_of_ended_tasks(&w.pool).await.unwrap().is_empty(), "idempotent");
}

#[tokio::test]
async fn set_result_preview_and_task_text_touch_only_the_rows_they_should() {
    let w = world().await;
    let id = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Running, None), OWNER, LEASE, None).await.unwrap();
    // A live row shows no preview yet; its task text can be set.
    assert!(!agent_run::set_result_preview(&w.pool, id, None, "early").await.unwrap());
    assert!(agent_run::set_task_text(&w.pool, id, OWNER, 0, "the task").await.unwrap());
    assert!(agent_run::finish_pooled(&w.pool, id, OWNER, 0, RunStatus::Completed, &RunCounts::default(), "").await.unwrap());
    assert!(!agent_run::set_task_text(&w.pool, id, OWNER, 0, "late").await.unwrap(), "an ended row keeps its task text");
    assert!(agent_run::set_result_preview(&w.pool, id, None, &"é".repeat(3000)).await.unwrap());
    let row = agent_run::get(&w.pool, id).await.unwrap().unwrap();
    assert_eq!((row.task_text.as_str(), row.result_preview.chars().count()), ("the task", 2000));
    // Principal erasure deletes the run row (no marker is ever written into it), so a late preview write finds nothing and
    // never resurrects or overwrites an erased run.
    sqlx::query("DELETE FROM agent_run WHERE principal = $1").bind(w.user).execute(&w.pool).await.unwrap();
    assert!(!agent_run::set_result_preview(&w.pool, id, None, "late").await.unwrap());
    assert!(agent_run::get(&w.pool, id).await.unwrap().is_none());
}

#[tokio::test]
async fn finish_keeps_a_guarded_preview_written_first() {
    let w = world().await;
    let task = agent_task(&w, "running").await;
    let id = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Pending, Some(task)), OWNER, LEASE, None).await.unwrap();
    assert!(agent_run::claim_pending(&w.pool, 10, OWNER, LEASE).await.unwrap().iter().any(|r| r.id == id));
    // The follow-up delivered before the run was finished: a background row takes the preview while still running.
    assert!(agent_run::set_result_preview(&w.pool, id, Some((OWNER, 0)), "guarded").await.unwrap());
    assert!(agent_run::finish_pooled(&w.pool, id, OWNER, 0, RunStatus::Completed, &RunCounts::default(), "").await.unwrap());
    let row = agent_run::get(&w.pool, id).await.unwrap().unwrap();
    assert_eq!((row.status.as_str(), row.result_preview.as_str()), ("completed", "guarded"));
}

#[tokio::test]
async fn finish_with_a_fixed_text_still_overwrites() {
    let w = world().await;
    let task = agent_task(&w, "running").await;
    let id = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Pending, Some(task)), OWNER, LEASE, None).await.unwrap();
    assert!(agent_run::claim_pending(&w.pool, 10, OWNER, LEASE).await.unwrap().iter().any(|r| r.id == id));
    assert!(agent_run::set_result_preview(&w.pool, id, Some((OWNER, 0)), "guarded").await.unwrap());
    assert!(agent_run::finish_pooled(&w.pool, id, OWNER, 0, RunStatus::Failed, &RunCounts::default(), "the run failed").await.unwrap());
    let row = agent_run::get(&w.pool, id).await.unwrap().unwrap();
    assert_eq!(row.result_preview, "the run failed");
}

#[tokio::test]
async fn attachments_default_empty() {
    use kubeclaw_store::agent_run::RunAttachment;
    let w = world().await;
    let plain = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Running, None), OWNER, LEASE, None).await.unwrap();
    assert_eq!(agent_run::get(&w.pool, plain).await.unwrap().unwrap().attachments, serde_json::json!([]));
    // The column itself defaults to [] when an insert does not name it.
    let raw = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO agent_run (id, profile, mode, principal, conversation_id, channel_instance_id, conversation_ref, \
            parent_turn_id, parent_tool_use_id, status, profile_snapshot, effective_tools, task_text) \
         VALUES ($1, 'general', 'foreground', $2, $3, 'c1', 'room', 't', 'u', 'running', '{}', '[]', '')",
    )
    .bind(raw)
    .bind(w.user)
    .bind(w.conv)
    .execute(&w.pool)
    .await
    .unwrap();
    assert_eq!(agent_run::get(&w.pool, raw).await.unwrap().unwrap().attachments, serde_json::json!([]));

    let mut run = new_run(&w, RunStatus::Running, None);
    run.attachments = vec![RunAttachment { handle: "att_aaaaaaaaaaaa".into(), sha256: "a".repeat(64), mime: "image/png".into(), size: 7, name: None }];
    let id = agent_run::insert(&w.pool, &run, OWNER, LEASE, None).await.unwrap();
    let got = agent_run::get(&w.pool, id).await.unwrap().unwrap().attachments;
    assert_eq!(got[0]["handle"], "att_aaaaaaaaaaaa");
    assert_eq!(got[0]["name"], serde_json::Value::Null);
}

#[tokio::test]
async fn started_by_defaults_to_model() {
    let w = world().await;
    let plain = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Running, None), OWNER, LEASE, None).await.unwrap();
    let row = agent_run::get(&w.pool, plain).await.unwrap().unwrap();
    assert_eq!((row.started_by.as_str(), row.started_via.as_deref()), ("model", None));
    // The column itself defaults to 'model' when an insert does not name it.
    let raw = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO agent_run (id, profile, mode, principal, conversation_id, channel_instance_id, conversation_ref, \
            parent_turn_id, parent_tool_use_id, status, profile_snapshot, effective_tools, task_text) \
         VALUES ($1, 'general', 'foreground', $2, $3, 'c1', 'room', 't', 'u', 'running', '{}', '[]', '')",
    )
    .bind(raw)
    .bind(w.user)
    .bind(w.conv)
    .execute(&w.pool)
    .await
    .unwrap();
    let row = agent_run::get(&w.pool, raw).await.unwrap().unwrap();
    assert_eq!((row.started_by.as_str(), row.started_via.as_deref()), ("model", None));
}

#[tokio::test]
async fn started_by_capability_round_trips_and_the_check_refuses_others() {
    let w = world().await;
    let mut run = new_run(&w, RunStatus::Running, None);
    run.started_by = StartedBy::Capability;
    run.started_via = Some("capability:echo".into());
    let id = agent_run::insert(&w.pool, &run, OWNER, LEASE, None).await.unwrap();
    let row = agent_run::get(&w.pool, id).await.unwrap().unwrap();
    assert_eq!((row.started_by.as_str(), row.started_via.as_deref()), ("capability", Some("capability:echo")));
    let bad = sqlx::query("UPDATE agent_run SET started_by = 'robot' WHERE id = $1").bind(id).execute(&w.pool).await;
    assert!(bad.is_err(), "the CHECK refuses other values");
}

#[tokio::test]
async fn started_via_must_match_started_by() {
    let w = world().await;
    let mut run = new_run(&w, RunStatus::Running, None);
    run.started_by = StartedBy::Capability;
    run.started_via = None;
    assert!(agent_run::insert(&w.pool, &run, OWNER, LEASE, None).await.is_err(), "capability without a via is refused");
    let mut run = new_run(&w, RunStatus::Running, None);
    run.started_via = Some("capability:echo".into());
    assert!(agent_run::insert(&w.pool, &run, OWNER, LEASE, None).await.is_err(), "a model run with a via is refused");
    // Positive control: the consistent pairs insert.
    let mut ok = new_run(&w, RunStatus::Running, None);
    ok.started_by = StartedBy::Capability;
    ok.started_via = Some("capability:echo".into());
    agent_run::insert(&w.pool, &ok, OWNER, LEASE, None).await.unwrap();
    agent_run::insert(&w.pool, &new_run(&w, RunStatus::Running, None), OWNER, LEASE, None).await.unwrap();
}

#[tokio::test]
async fn started_via_must_carry_the_capability_prefix_and_a_name() {
    let w = world().await;
    for bad in ["echo", "capability:", "Capability:echo", "tool:echo", ""] {
        let mut run = new_run(&w, RunStatus::Running, None);
        run.started_by = StartedBy::Capability;
        run.started_via = Some(bad.into());
        assert!(agent_run::insert(&w.pool, &run, OWNER, LEASE, None).await.is_err(), "{bad:?} is refused");
    }
    let mut ok = new_run(&w, RunStatus::Running, None);
    ok.started_by = StartedBy::Capability;
    ok.started_via = Some("capability:echo".into());
    agent_run::insert(&w.pool, &ok, OWNER, LEASE, None).await.unwrap();
}


async fn running(w: &World, owner: Uuid) -> Uuid {
    agent_run::insert(&w.pool, &new_run(w, RunStatus::Running, None), owner, LEASE, None).await.unwrap()
}

/// A claimed background row (`mode = background`, task running) owned by `owner`.
async fn claimed_background(w: &World, owner: Uuid) -> (Uuid, Uuid) {
    let task = agent_task(w, "running").await;
    let id = agent_run::insert(&w.pool, &new_run(w, RunStatus::Pending, Some(task)), OWNER, LEASE, None).await.unwrap();
    let got = agent_run::claim_pending(&w.pool, 10, owner, LEASE).await.unwrap();
    assert!(got.iter().any(|r| r.id == id));
    (id, task)
}

async fn expire(w: &World, id: Uuid) {
    sqlx::query("UPDATE agent_run SET lease_until = now() - interval '1 second' WHERE id = $1").bind(id).execute(&w.pool).await.unwrap();
}

#[tokio::test]
async fn acquire_sets_owner_and_lease() {
    let w = world().await;
    let me = Uuid::new_v4();
    let fg = running(&w, me).await;
    let row = agent_run::get(&w.pool, fg).await.unwrap().unwrap();
    assert_eq!(row.owner_instance, Some(me));
    let until = row.lease_until.expect("lease");
    let secs = (until - chrono::Utc::now()).num_seconds();
    assert!((55..=61).contains(&secs), "lease about 60 s ahead, got {secs}");
    // A pending row has neither; claiming sets both.
    let task = agent_task(&w, "running").await;
    let p = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Pending, Some(task)), me, LEASE, None).await.unwrap();
    let row = agent_run::get(&w.pool, p).await.unwrap().unwrap();
    assert_eq!((row.owner_instance, row.lease_until), (None, None));
    let claimed = agent_run::claim_pending(&w.pool, 10, me, LEASE).await.unwrap();
    let c = claimed.iter().find(|r| r.id == p).unwrap();
    assert_eq!(c.owner_instance, Some(me));
    assert!(c.lease_until.is_some());
}

#[tokio::test]
async fn renew_returns_only_the_callers_running_rows() {
    let w = world().await;
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    let mine = running(&w, a).await;
    let ended = running(&w, a).await;
    let theirs = running(&w, b).await;
    agent_run::finish_pooled(&w.pool, ended, a, 0, RunStatus::Completed, &RunCounts::default(), "").await.unwrap();
    sqlx::query("UPDATE agent_run SET lease_until = now() + interval '1 second' WHERE id = ANY($1)").bind(vec![mine, ended, theirs]).execute(&w.pool).await.unwrap();
    let got = agent_run::renew_leases(&w.pool, a, LEASE, &[]).await.unwrap();
    assert_eq!(got, vec![mine]);
    let pool = w.pool.clone();
    let secs = |id| { let pool = pool.clone(); async move { (agent_run::get(&pool, id).await.unwrap().unwrap().lease_until.unwrap() - chrono::Utc::now()).num_seconds() } };
    assert!(secs(mine).await > 50, "renewed");
    assert!(secs(theirs).await < 5, "a peer's row is untouched");
    assert!(secs(ended).await < 5, "an ended row is untouched");
}

#[tokio::test]
async fn release_sets_the_lease_to_now_for_the_owners_running_rows_only() {
    let w = world().await;
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    let mine = running(&w, a).await;
    let theirs = running(&w, b).await;
    assert_eq!(agent_run::release_leases(&w.pool, a).await.unwrap(), 1);
    let m = agent_run::get(&w.pool, mine).await.unwrap().unwrap();
    assert!(m.lease_until.unwrap() <= chrono::Utc::now(), "lapsed");
    assert_eq!(m.owner_instance, Some(a), "release keeps the owner");
    assert!(agent_run::get(&w.pool, theirs).await.unwrap().unwrap().lease_until.unwrap() > chrono::Utc::now());
}

#[tokio::test]
async fn recover_takes_only_expired_or_null_running_rows_and_clears_the_owner() {
    let w = world().await;
    let a = Uuid::new_v4();
    let live = running(&w, a).await;
    let lapsed = running(&w, a).await;
    expire(&w, lapsed).await;
    let null_lease = running(&w, a).await;
    sqlx::query("UPDATE agent_run SET lease_until = NULL, owner_instance = NULL WHERE id = $1").bind(null_lease).execute(&w.pool).await.unwrap();
    let ended = running(&w, a).await;
    agent_run::finish_pooled(&w.pool, ended, a, 0, RunStatus::Completed, &RunCounts::default(), "done").await.unwrap();
    expire(&w, ended).await;
    let task = agent_task(&w, "running").await;
    let pending = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Pending, Some(task)), OWNER, LEASE, None).await.unwrap();

    let got = recover0(&w.pool, 10).await.unwrap();
    let mut ids: Vec<_> = got.iter().map(|r| r.id).collect();
    ids.sort();
    let mut want = vec![lapsed, null_lease];
    want.sort();
    assert_eq!(ids, want);
    for r in &got {
        assert_eq!((r.status.as_str(), r.owner_instance, r.result_preview.as_str()), ("failed", None, agent_run::RECOVERED_PREVIEW));
        assert!(r.ended_at.is_some());
    }
    assert_eq!(agent_run::get(&w.pool, live).await.unwrap().unwrap().status, "running");
    assert_eq!(agent_run::get(&w.pool, ended).await.unwrap().unwrap().result_preview, "done");
    assert_eq!(agent_run::get(&w.pool, pending).await.unwrap().unwrap().status, "pending");
    assert!(recover0(&w.pool, 10).await.unwrap().is_empty(), "idempotent");
}

#[tokio::test]
async fn recover_honours_limit_and_skip_locked() {
    let w = world().await;
    let a = Uuid::new_v4();
    let mut ids = vec![];
    for _ in 0..6 {
        let id = running(&w, a).await;
        expire(&w, id).await;
        ids.push(id);
    }
    assert_eq!(recover0(&w.pool, 2).await.unwrap().len(), 2, "LIMIT");
    // Two concurrent recovers never take the same row.
    let (x, y) = tokio::join!(recover0(&w.pool, 10), recover0(&w.pool, 10));
    let (x, y) = (x.unwrap(), y.unwrap());
    let mut all: Vec<_> = x.iter().chain(y.iter()).map(|r| r.id).collect();
    assert_eq!(all.len(), 4, "the 4 remaining rows, once each");
    all.sort();
    all.dedup();
    assert_eq!(all.len(), 4);
    // A row locked by another transaction is skipped, not waited for.
    let locked = running(&w, a).await;
    expire(&w, locked).await;
    let free = running(&w, a).await;
    expire(&w, free).await;
    let mut tx = w.pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM agent_run WHERE id = $1 FOR UPDATE").bind(locked).fetch_one(&mut *tx).await.unwrap();
    let got = recover0(&w.pool, 10).await.unwrap();
    assert_eq!(got.iter().map(|r| r.id).collect::<Vec<_>>(), vec![free]);
    tx.rollback().await.unwrap();
    assert_eq!(recover0(&w.pool, 10).await.unwrap().len(), 1);
}

#[tokio::test]
async fn finish_is_fenced_by_the_owner_and_never_ends_a_pending_row() {
    let w = world().await;
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    let id = running(&w, a).await;
    let c = RunCounts::default();
    assert!(!agent_run::finish_pooled(&w.pool, id, b, 0, RunStatus::Completed, &c, "").await.unwrap(), "foreign owner: no-op");
    assert_eq!(agent_run::get(&w.pool, id).await.unwrap().unwrap().status, "running");
    assert!(agent_run::finish_pooled(&w.pool, id, a, 0, RunStatus::Completed, &c, "").await.unwrap(), "own owner");
    // A recovered row (owner cleared) cannot be finished by its former owner.
    let r = running(&w, a).await;
    expire(&w, r).await;
    recover0(&w.pool, 10).await.unwrap();
    assert!(!agent_run::finish_pooled(&w.pool, r, a, 0, RunStatus::Completed, &c, "").await.unwrap());
    // `finish` never ends a pending row (no owner).
    let task = agent_task(&w, "running").await;
    let p = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Pending, Some(task)), OWNER, LEASE, None).await.unwrap();
    assert!(!agent_run::finish_pooled(&w.pool, p, a, 0, RunStatus::Cancelled, &c, "").await.unwrap());
    assert_eq!(agent_run::get(&w.pool, p).await.unwrap().unwrap().status, "pending");
}

#[tokio::test]
async fn set_task_text_is_fenced_by_the_owner() {
    let w = world().await;
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    let id = running(&w, a).await;
    assert!(!agent_run::set_task_text(&w.pool, id, b, 0, "no").await.unwrap());
    assert!(agent_run::set_task_text(&w.pool, id, a, 0, "yes").await.unwrap());
    assert_eq!(agent_run::get(&w.pool, id).await.unwrap().unwrap().task_text, "yes");
}

#[tokio::test]
async fn set_result_preview_owner_rules() {
    let w = world().await;
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    // Running background, own owner: writes. Foreign: no-op.
    let (bg, _) = claimed_background(&w, a).await;
    assert!(!agent_run::set_result_preview(&w.pool, bg, Some((b, 0)), "foreign").await.unwrap());
    assert!(agent_run::set_result_preview(&w.pool, bg, Some((a, 0)), "own").await.unwrap());
    assert_eq!(agent_run::get(&w.pool, bg).await.unwrap().unwrap().result_preview, "own");
    // Running foreground: no-op even for its owner.
    let fg = running(&w, a).await;
    assert!(!agent_run::set_result_preview(&w.pool, fg, Some((a, 0)), "early").await.unwrap());
    // Ended, whoever owned it (or recovered with no owner): writes.
    agent_run::finish_pooled(&w.pool, fg, a, 0, RunStatus::Completed, &RunCounts::default(), "").await.unwrap();
    assert!(agent_run::set_result_preview(&w.pool, fg, Some((b, 0)), "post-end").await.unwrap());
    assert_eq!(agent_run::get(&w.pool, fg).await.unwrap().unwrap().result_preview, "post-end");
    expire(&w, bg).await;
    recover0(&w.pool, 10).await.unwrap();
    assert!(agent_run::set_result_preview(&w.pool, bg, Some((a, 0)), "after recovery").await.unwrap());
}

#[tokio::test]
async fn ended_runs_with_a_running_task_are_swept_after_the_grace() {
    let w = world().await;
    let a = Uuid::new_v4();
    let grace = std::time::Duration::from_secs(60);
    let c = RunCounts::default();
    // Old ended background row, task still running: listed with its status.
    let (old, old_task) = claimed_background(&w, a).await;
    agent_run::finish_pooled(&w.pool, old, a, 0, RunStatus::Completed, &c, "").await.unwrap();
    sqlx::query("UPDATE agent_run SET ended_at = now() - interval '2 minutes' WHERE id = $1").bind(old).execute(&w.pool).await.unwrap();
    // Recovered row: status failed.
    let (rec, rec_task) = claimed_background(&w, a).await;
    expire(&w, rec).await;
    recover0(&w.pool, 10).await.unwrap();
    sqlx::query("UPDATE agent_run SET ended_at = now() - interval '2 minutes' WHERE id = $1").bind(rec).execute(&w.pool).await.unwrap();
    // Within the grace: not listed. Task already ended: not listed. Still running: not listed. Foreground: not listed.
    let (fresh, _) = claimed_background(&w, a).await;
    agent_run::finish_pooled(&w.pool, fresh, a, 0, RunStatus::Completed, &c, "").await.unwrap();
    let (done, done_task) = claimed_background(&w, a).await;
    agent_run::finish_pooled(&w.pool, done, a, 0, RunStatus::Completed, &c, "").await.unwrap();
    sqlx::query("UPDATE agent_run SET ended_at = now() - interval '2 minutes' WHERE id = $1").bind(done).execute(&w.pool).await.unwrap();
    sqlx::query("UPDATE task SET status = 'cancelled', ended_at = now(), cancelled_by = 'test' WHERE id = $1").bind(done_task).execute(&w.pool).await.unwrap();
    let (live, _) = claimed_background(&w, a).await;
    let fg = running(&w, a).await;
    agent_run::finish_pooled(&w.pool, fg, a, 0, RunStatus::Completed, &c, "").await.unwrap();
    sqlx::query("UPDATE agent_run SET ended_at = now() - interval '2 minutes' WHERE id = ANY($1)").bind(vec![fg, live]).execute(&w.pool).await.unwrap();

    let mut got = agent_run::ended_runs_with_running_task(&w.pool, grace, 10).await.unwrap();
    got.sort_by_key(|r| r.run_id);
    let mut want = vec![
        agent_run::EndedRunOpenTask { run_id: old, task_id: old_task, profile: "general".into(), status: "completed".into(), recovered: false },
        agent_run::EndedRunOpenTask { run_id: rec, task_id: rec_task, profile: "general".into(), status: "failed".into(), recovered: true },
    ];
    want.sort_by_key(|r| r.run_id);
    assert_eq!(got, want);
    assert_eq!(agent_run::ended_runs_with_running_task(&w.pool, grace, 1).await.unwrap().len(), 1, "LIMIT");
}

#[tokio::test]
async fn set_result_preview_with_no_owner_never_writes_a_running_row() {
    let w = world().await;
    let a = Uuid::new_v4();
    // A running background row, even an owned one: `None` is for post-end callers and writes nothing.
    let (bg, _) = claimed_background(&w, a).await;
    assert!(!agent_run::set_result_preview(&w.pool, bg, None, "x").await.unwrap());
    assert_eq!(agent_run::get(&w.pool, bg).await.unwrap().unwrap().result_preview, "");
    // A NULL-owner running background row (a pre-lease row) too.
    sqlx::query("UPDATE agent_run SET owner_instance = NULL, lease_until = NULL WHERE id = $1").bind(bg).execute(&w.pool).await.unwrap();
    assert!(!agent_run::set_result_preview(&w.pool, bg, None, "x").await.unwrap());
    // After the end it writes, whoever ended the row.
    expire(&w, bg).await;
    recover0(&w.pool, 10).await.unwrap();
    assert!(agent_run::set_result_preview(&w.pool, bg, None, "post-end").await.unwrap());
    assert_eq!(agent_run::get(&w.pool, bg).await.unwrap().unwrap().result_preview, "post-end");
}

#[tokio::test]
async fn a_renew_racing_a_recover_has_one_winner() {
    let w = world().await;
    let a = Uuid::new_v4();
    // Renew commits first: the row is no longer expired, recovery takes nothing.
    let first = running(&w, a).await;
    expire(&w, first).await;
    assert_eq!(agent_run::renew_leases(&w.pool, a, LEASE, &[]).await.unwrap(), vec![first]);
    assert!(recover0(&w.pool, 10).await.unwrap().is_empty(), "the renew won");
    assert_eq!(agent_run::get(&w.pool, first).await.unwrap().unwrap().status, "running");
    // Recover commits first: the renew finds no running row of the owner.
    let second = running(&w, a).await;
    expire(&w, second).await;
    let got = recover0(&w.pool, 10).await.unwrap();
    assert_eq!(got.iter().map(|r| r.id).collect::<Vec<_>>(), vec![second]);
    let renewed = agent_run::renew_leases(&w.pool, a, LEASE, &[]).await.unwrap();
    assert!(!renewed.contains(&second), "the recover won; the renew is a no-op for that row");
    assert_eq!(agent_run::get(&w.pool, second).await.unwrap().unwrap().status, "failed");
    // Concurrent: exactly one of the two outcomes, never both and never a revived row.
    for _ in 0..10 {
        let id = running(&w, a).await;
        expire(&w, id).await;
        let (r, c) = tokio::join!(agent_run::renew_leases(&w.pool, a, LEASE, &[]), recover0(&w.pool, 10));
        let (renewed, recovered) = (r.unwrap().contains(&id), c.unwrap().iter().any(|x| x.id == id));
        let status = agent_run::get(&w.pool, id).await.unwrap().unwrap().status;
        match (renewed, recovered) {
            (true, false) => assert_eq!(status, "running"),
            (false, true) => assert_eq!(status, "failed"),
            // renew first, then recovery re-checked the new lease and skipped; or recover first and renew skipped the ended row
            other => panic!("renew and recover must not both win or both lose: {other:?} {status}"),
        }
    }
}

#[tokio::test]
async fn renew_renews_a_null_lease_running_row_of_this_owner() {
    let w = world().await;
    let a = Uuid::new_v4();
    let id = running(&w, a).await;
    sqlx::query("UPDATE agent_run SET lease_until = NULL WHERE id = $1").bind(id).execute(&w.pool).await.unwrap();
    assert_eq!(agent_run::renew_leases(&w.pool, a, LEASE, &[]).await.unwrap(), vec![id]);
    let secs = (agent_run::get(&w.pool, id).await.unwrap().unwrap().lease_until.unwrap() - chrono::Utc::now()).num_seconds();
    assert!(secs > 50, "a NULL lease becomes now + lease");
    assert!(recover0(&w.pool, 10).await.unwrap().is_empty());
}

#[tokio::test]
async fn renew_skips_a_background_row_that_is_not_live() {
    let w = world().await;
    let a = Uuid::new_v4();
    let (live, _) = claimed_background(&w, a).await;
    let (orphan, _) = claimed_background(&w, a).await;
    let fg = running(&w, a).await;
    sqlx::query("UPDATE agent_run SET lease_until = now() + interval '1 second' WHERE id = ANY($1)").bind(vec![live, orphan, fg]).execute(&w.pool).await.unwrap();
    let mut got = agent_run::renew_leases(&w.pool, a, LEASE, &[live]).await.unwrap();
    got.sort();
    let mut want = vec![live, fg];
    want.sort();
    assert_eq!(got, want, "the listed background row and the foreground row are renewed, the orphan is not");
    let left = |id| { let pool = w.pool.clone(); async move { (agent_run::get(&pool, id).await.unwrap().unwrap().lease_until.unwrap() - chrono::Utc::now()).num_seconds() } };
    assert!(left(orphan).await < 5, "the orphan keeps its lapsing lease");
    assert!(left(live).await > 50 && left(fg).await > 50);
}

/// Cycle 5 behaviour: `max_resumes = 0`, so only the failed set matters.
async fn recover0(pool: &PgPool, limit: i64) -> anyhow::Result<Vec<RunRow>> {
    let r = agent_run::recover_expired(pool, limit, 0).await?;
    assert!(r.requeued.is_empty(), "max_resumes 0 never requeues");
    Ok(r.failed)
}

// ---- docs/specs/2026-11-24-v2-agent-run-transcripts.md section 5, Store ----

async fn msgs(w: &World, run: Uuid) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM agent_run_message WHERE run_id = $1").bind(run).fetch_one(&w.pool).await.unwrap()
}

async fn append(w: &World, run: Uuid, owner: Uuid, execution: i32, first: i32, n: i32, counts: &RunCounts) -> Appended {
    let content: Vec<Value> = (0..n).map(|i| json!([{"type": "text", "text": format!("m{}", first + i)}])).collect();
    let rows: Vec<(&str, &Value, Option<i32>)> = content.iter().map(|c| ("assistant", c, Some(7))).collect();
    let mut conn = w.pool.acquire().await.unwrap();
    agent_run::append_transcript(&mut conn, run, owner, execution, first, &rows, counts, None).await.unwrap()
}

fn counts(n: i32) -> RunCounts {
    RunCounts { iterations: n, tool_calls: n, model_calls: n, input_tokens: i64::from(n) * 10, output_tokens: i64::from(n) * 5 }
}

#[tokio::test]
async fn append_is_owner_and_execution_conditional_and_writes_counters() {
    let w = world().await;
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    let (id, _) = claimed_background(&w, a).await;
    assert_eq!(append(&w, id, b, 0, 1, 2, &counts(9)).await, Appended::Fenced, "foreign owner");
    assert_eq!(append(&w, id, a, 1, 1, 2, &counts(9)).await, Appended::Fenced, "stale (other) execution");
    assert_eq!(msgs(&w, id).await, 0);
    let row = agent_run::get(&w.pool, id).await.unwrap().unwrap();
    assert_eq!((row.iterations, row.input_tokens), (0, 0), "a fenced append writes no counters");

    assert_eq!(append(&w, id, a, 0, 1, 2, &counts(3)).await, Appended::Appended);
    assert_eq!(append(&w, id, a, 0, 3, 1, &counts(4)).await, Appended::Appended);
    let row = agent_run::get(&w.pool, id).await.unwrap().unwrap();
    assert_eq!((row.iterations, row.tool_calls, row.model_calls, row.input_tokens, row.output_tokens), (4, 4, 4, 40, 20));
    assert_eq!(msgs(&w, id).await, 3);
    // an ended run is fenced too
    agent_run::finish_pooled(&w.pool, id, a, 0, RunStatus::Completed, &counts(4), "").await.unwrap();
    assert_eq!(append(&w, id, a, 0, 4, 1, &counts(5)).await, Appended::Fenced);
}

#[tokio::test]
async fn append_scrubs_nul_and_a_duplicate_seq_rolls_back_the_counters() {
    let w = world().await;
    let a = Uuid::new_v4();
    let (id, _) = claimed_background(&w, a).await;
    let c = json!([{"type": "text", "text": "a\u{0}b"}]);
    let mut conn = w.pool.acquire().await.unwrap();
    agent_run::append_transcript(&mut conn, id, a, 0, 1, &[("tool", &c, None)], &counts(1), None).await.unwrap();
    let got: Value = sqlx::query_scalar("SELECT content FROM agent_run_message WHERE run_id = $1").bind(id).fetch_one(&w.pool).await.unwrap();
    assert_eq!(got[0]["text"], "a\u{FFFD}b");
    // a colliding seq errors and the whole transaction (counters included) is undone
    assert!(agent_run::append_transcript(&mut conn, id, a, 0, 1, &[("tool", &c, None)], &counts(8), None).await.is_err());
    assert_eq!(agent_run::get(&w.pool, id).await.unwrap().unwrap().iterations, 1);
}

#[tokio::test]
async fn mark_not_resumable_is_owner_and_execution_conditional() {
    let w = world().await;
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    let (id, _) = claimed_background(&w, a).await;
    assert!(!agent_run::mark_not_resumable(&w.pool, id, b, 0).await.unwrap());
    assert!(!agent_run::mark_not_resumable(&w.pool, id, a, 1).await.unwrap());
    assert!(agent_run::get(&w.pool, id).await.unwrap().unwrap().resumable);
    assert!(agent_run::mark_not_resumable(&w.pool, id, a, 0).await.unwrap());
    assert!(!agent_run::get(&w.pool, id).await.unwrap().unwrap().resumable);
}

#[tokio::test]
async fn compaction_is_atomic_and_fenced_and_load_returns_the_rest_in_order() {
    let w = world().await;
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    let (id, _) = claimed_background(&w, a).await;
    append(&w, id, a, 0, 1, 5, &counts(1)).await;
    let mut conn = w.pool.acquire().await.unwrap();
    let r = agent_run::compact_transcript(&mut conn, id, b, 0, "S", 3, &counts(2)).await.unwrap();
    assert_eq!(r, Compacted::Fenced, "foreign owner");
    let r = agent_run::compact_transcript(&mut conn, id, a, 1, "S", 3, &counts(2)).await.unwrap();
    assert_eq!(r, Compacted::Fenced, "stale execution");
    assert_eq!(msgs(&w, id).await, 5);
    let row = agent_run::get(&w.pool, id).await.unwrap().unwrap();
    let (summary, through, _) = agent_run::load_transcript(&w.pool, id).await.unwrap();
    assert_eq!((row.compactions, summary, through, row.iterations), (0, None, None, 1));

    let r = agent_run::compact_transcript(&mut conn, id, a, 0, "S1", 3, &counts(2)).await.unwrap();
    assert_eq!(r, Compacted::Compacted);
    let row = agent_run::get(&w.pool, id).await.unwrap().unwrap();
    let (summary, through, rows) = agent_run::load_transcript(&w.pool, id).await.unwrap();
    assert_eq!((row.compactions, summary.as_deref(), through, row.iterations), (1, Some("S1"), Some(3), 2));
    assert_eq!(rows.iter().map(|r| r.seq).collect::<Vec<_>>(), vec![4, 5]);
    assert_eq!(rows[0].role, "assistant");
    assert_eq!(rows[0].prompt_tokens, Some(7));
    // a second compaction folds the first summary and counts again
    agent_run::compact_transcript(&mut conn, id, a, 0, "S2", 5, &counts(3)).await.unwrap();
    let (summary, through, rows) = agent_run::load_transcript(&w.pool, id).await.unwrap();
    assert_eq!((summary.as_deref(), through, rows.len()), (Some("S2"), Some(5), 0));
    assert_eq!(agent_run::get(&w.pool, id).await.unwrap().unwrap().compactions, 2);
}

#[tokio::test]
async fn finish_deletes_the_transcript_only_when_it_moved_the_row() {
    let w = world().await;
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    let (id, _) = claimed_background(&w, a).await;
    append(&w, id, a, 0, 1, 3, &counts(1)).await;
    let c = RunCounts::default();
    assert!(!agent_run::finish_pooled(&w.pool, id, b, 0, RunStatus::Completed, &c, "").await.unwrap(), "foreign owner");
    assert!(!agent_run::finish_pooled(&w.pool, id, a, 1, RunStatus::Completed, &c, "").await.unwrap(), "stale execution");
    assert_eq!(msgs(&w, id).await, 3, "a fenced finish keeps the rows");
    assert!(agent_run::finish_pooled(&w.pool, id, a, 0, RunStatus::Completed, &c, "").await.unwrap());
    assert_eq!(msgs(&w, id).await, 0);
}

#[tokio::test]
async fn execution_fences_the_other_running_row_writes() {
    let w = world().await;
    let a = Uuid::new_v4();
    let (id, _) = claimed_background(&w, a).await;
    assert!(!agent_run::set_task_text(&w.pool, id, a, 1, "x").await.unwrap());
    assert!(agent_run::set_task_text(&w.pool, id, a, 0, "x").await.unwrap());
    assert!(!agent_run::set_result_preview(&w.pool, id, Some((a, 1)), "p").await.unwrap());
    assert!(agent_run::set_result_preview(&w.pool, id, Some((a, 0)), "p").await.unwrap());
}

#[tokio::test]
async fn recover_requeues_eligible_background_rows_and_fails_the_rest() {
    let w = world().await;
    let a = Uuid::new_v4();
    let (eligible, _) = claimed_background(&w, a).await;
    let (maxed, _) = claimed_background(&w, a).await;
    let (late, late_task) = claimed_background(&w, a).await;
    let (unres, _) = claimed_background(&w, a).await;
    let fg = running(&w, a).await;
    for id in [eligible, maxed, late, unres, fg] {
        append(&w, id, a, 0, 1, 2, &counts(1)).await;
        expire(&w, id).await;
    }
    sqlx::query("UPDATE agent_run SET resume_count = 2 WHERE id = $1").bind(maxed).execute(&w.pool).await.unwrap();
    sqlx::query("UPDATE task SET deadline_at = now() - interval '1 second' WHERE id = $1").bind(late_task).execute(&w.pool).await.unwrap();
    assert!(agent_run::mark_not_resumable(&w.pool, unres, a, 0).await.unwrap());
    // the maxed row already holds execution 0 from the claim; set the preview so we can see it is emptied only on requeue
    sqlx::query("UPDATE agent_run SET result_preview = 'old' WHERE id = $1").bind(eligible).execute(&w.pool).await.unwrap();

    let r = agent_run::recover_expired(&w.pool, 10, 2).await.unwrap();
    let mut requeued: Vec<_> = r.requeued.iter().map(|x| x.id).collect();
    requeued.sort();
    assert_eq!(requeued, vec![eligible]);
    let mut failed: Vec<_> = r.failed.iter().map(|x| x.id).collect();
    failed.sort();
    let mut want = vec![maxed, late, unres, fg];
    want.sort();
    assert_eq!(failed, want);
    let q = &r.requeued[0];
    assert_eq!((q.status.as_str(), q.owner_instance, q.lease_until, q.resume_count, q.result_preview.as_str()), ("pending", None, None, 1, ""));
    assert!(q.ended_at.is_none());
    assert_eq!(msgs(&w, eligible).await, 2, "a requeued row keeps its transcript");
    for id in [maxed, late, unres, fg] {
        assert_eq!(msgs(&w, id).await, 0, "a failed row's transcript is deleted");
        let row = agent_run::get(&w.pool, id).await.unwrap().unwrap();
        assert_eq!((row.status.as_str(), row.result_preview.as_str()), ("failed", agent_run::RECOVERED_PREVIEW));
    }
    // max_resumes 0 fails even an eligible row
    let (zero, _) = claimed_background(&w, a).await;
    expire(&w, zero).await;
    let r = agent_run::recover_expired(&w.pool, 10, 0).await.unwrap();
    assert_eq!((r.requeued.len(), r.failed.len()), (0, 1));
}

#[tokio::test]
async fn claim_pending_keeps_started_at_and_counters_and_sets_execution() {
    let w = world().await;
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    let (id, _) = claimed_background(&w, a).await;
    assert_eq!(agent_run::get(&w.pool, id).await.unwrap().unwrap().execution, 0);
    append(&w, id, a, 0, 1, 1, &counts(6)).await;
    let first = agent_run::get(&w.pool, id).await.unwrap().unwrap().started_at.unwrap();
    expire(&w, id).await;
    assert_eq!(agent_run::recover_expired(&w.pool, 10, 2).await.unwrap().requeued.len(), 1);
    let got = agent_run::claim_pending(&w.pool, 10, b, LEASE).await.unwrap();
    let row = got.iter().find(|r| r.id == id).unwrap();
    assert_eq!((row.execution, row.resume_count, row.owner_instance), (1, 1, Some(b)));
    assert_eq!((row.iterations, row.input_tokens), (6, 60), "counters untouched");
    assert_eq!(row.started_at, Some(first), "started_at kept");
    // the old owner and the old execution are fenced
    assert_eq!(append(&w, id, a, 0, 2, 1, &counts(7)).await, Appended::Fenced);
    assert_eq!(append(&w, id, b, 0, 2, 1, &counts(7)).await, Appended::Fenced);
    assert_eq!(append(&w, id, b, 1, 2, 1, &counts(7)).await, Appended::Appended);
}

#[tokio::test]
async fn finish_pending_of_ended_tasks_deletes_the_transcript() {
    let w = world().await;
    let task = agent_task(&w, "running").await;
    let id = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Pending, Some(task)), OWNER, LEASE, None).await.unwrap();
    sqlx::query("INSERT INTO agent_run_message (run_id, seq, role, content) VALUES ($1, 1, 'user', '[]')").bind(id).execute(&w.pool).await.unwrap();
    assert!(agent_run::finish_pending_of_ended_tasks(&w.pool).await.unwrap().is_empty());
    assert_eq!(msgs(&w, id).await, 1, "a live pending row keeps it");
    sqlx::query("UPDATE task SET status = 'cancelled', ended_at = now(), cancelled_by = 'test' WHERE id = $1").bind(task).execute(&w.pool).await.unwrap();
    assert_eq!(agent_run::finish_pending_of_ended_tasks(&w.pool).await.unwrap().len(), 1);
    assert_eq!(msgs(&w, id).await, 0);
}

#[tokio::test]
async fn the_sweep_deletes_the_rows_of_ended_runs_older_than_the_grace_only() {
    let w = world().await;
    let a = Uuid::new_v4();
    let mut ids = vec![];
    for _ in 0..4 {
        let (id, _) = claimed_background(&w, a).await;
        sqlx::query("INSERT INTO agent_run_message (run_id, seq, role, content) VALUES ($1, 1, 'user', '[]')").bind(id).execute(&w.pool).await.unwrap();
        ids.push(id);
    }
    let [running_id, old, fresh, pending_id] = ids[..] else { unreachable!() };
    sqlx::query("UPDATE agent_run SET status = 'failed', ended_at = now() - interval '5 minutes' WHERE id = $1").bind(old).execute(&w.pool).await.unwrap();
    sqlx::query("UPDATE agent_run SET status = 'failed', ended_at = now() WHERE id = $1").bind(fresh).execute(&w.pool).await.unwrap();
    sqlx::query("UPDATE agent_run SET status = 'pending', owner_instance = NULL WHERE id = $1").bind(pending_id).execute(&w.pool).await.unwrap();
    assert_eq!(agent_run::sweep_ended_transcripts(&w.pool, LEASE).await.unwrap(), 1);
    assert_eq!((msgs(&w, old).await, msgs(&w, fresh).await, msgs(&w, running_id).await, msgs(&w, pending_id).await), (0, 1, 1, 1));
    assert_eq!(agent_run::sweep_ended_transcripts(&w.pool, LEASE).await.unwrap(), 0);
}

#[tokio::test]
async fn deleting_the_conversation_deletes_the_transcript() {
    let w = world().await;
    let a = Uuid::new_v4();
    let (id, _) = claimed_background(&w, a).await;
    append(&w, id, a, 0, 1, 2, &counts(1)).await;
    sqlx::query("DELETE FROM conversation WHERE id = $1").bind(w.conv).execute(&w.pool).await.unwrap();
    assert_eq!(msgs(&w, id).await, 0);
}

// ---- review fixes: deterministic concurrency, recovery of a dead background task, gaps, monotone cut ----

/// Waits until some other backend of this database is blocked on a lock (no sleeps tied to timing, only a bounded poll).
async fn wait_for_lock_waiter(pool: &PgPool) {
    for _ in 0..500 {
        let n: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity WHERE datname = current_database() AND wait_event_type = 'Lock' AND pid <> pg_backend_pid()",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        if n > 0 {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("no backend ever blocked on a lock");
}

async fn append_in(tx: &mut sqlx::Transaction<'_, sqlx::Postgres>, run: Uuid, owner: Uuid, first: i32) -> Appended {
    let c = json!([{"type": "text", "text": "x"}]);
    agent_run::append_transcript(&mut **tx, run, owner, 0, first, &[("assistant", &c, Some(1))], &counts(2), None).await.unwrap()
}

#[tokio::test]
async fn t12_an_append_in_flight_before_finish_is_deleted_by_finish() {
    let w = world().await;
    let a = Uuid::new_v4();
    let (id, _) = claimed_background(&w, a).await;
    append(&w, id, a, 0, 1, 2, &counts(1)).await;
    let mut tx_a = w.pool.begin().await.unwrap();
    assert_eq!(append_in(&mut tx_a, id, a, 3).await, Appended::Appended); // holds the row lock, uncommitted
    let pool = w.pool.clone();
    let fin = tokio::spawn(async move { agent_run::finish_pooled(&pool, id, a, 0, RunStatus::Completed, &RunCounts::default(), "").await.unwrap() });
    wait_for_lock_waiter(&w.pool).await;
    tx_a.commit().await.unwrap();
    assert!(fin.await.unwrap(), "finish moved the row once A committed");
    assert_eq!(msgs(&w, id).await, 0, "the DELETE is a later statement, so it sees A's committed row");
}

#[tokio::test]
async fn t12_an_append_blocked_behind_finish_is_fenced_and_inserts_nothing() {
    let w = world().await;
    let a = Uuid::new_v4();
    let (id, _) = claimed_background(&w, a).await;
    append(&w, id, a, 0, 1, 2, &counts(1)).await;
    let mut tx_b = w.pool.begin().await.unwrap();
    assert!(agent_run::finish(&mut tx_b, id, a, 0, RunStatus::Completed, &RunCounts::default(), "").await.unwrap()); // uncommitted
    let pool = w.pool.clone();
    let app = tokio::spawn(async move {
        let mut conn = pool.acquire().await.unwrap();
        let c = json!([{"type": "text", "text": "late"}]);
        agent_run::append_transcript(&mut conn, id, a, 0, 3, &[("assistant", &c, None)], &counts(3), None).await.unwrap()
    });
    wait_for_lock_waiter(&w.pool).await;
    tx_b.commit().await.unwrap();
    assert_eq!(app.await.unwrap(), Appended::Fenced);
    assert_eq!(msgs(&w, id).await, 0);
}

#[tokio::test]
async fn t6_recover_skips_a_row_locked_by_an_append_in_flight() {
    let w = world().await;
    let a = Uuid::new_v4();
    let (id, _) = claimed_background(&w, a).await;
    append(&w, id, a, 0, 1, 2, &counts(1)).await;
    expire(&w, id).await;
    let mut tx_a = w.pool.begin().await.unwrap();
    assert_eq!(append_in(&mut tx_a, id, a, 3).await, Appended::Appended);
    let r = tokio::time::timeout(std::time::Duration::from_secs(10), agent_run::recover_expired(&w.pool, 10, 2)).await.expect("recovery skips the locked row instead of waiting").unwrap();
    assert!(r.requeued.is_empty() && r.failed.is_empty(), "SKIP LOCKED passes over the locked row");
    tx_a.commit().await.unwrap();
    let row = agent_run::get(&w.pool, id).await.unwrap().unwrap();
    assert_eq!(row.status, "running");
    assert_eq!(msgs(&w, id).await, 3);
}

#[tokio::test]
async fn recover_fails_a_background_row_whose_task_is_not_running() {
    let w = world().await;
    let a = Uuid::new_v4();
    let (id, task) = claimed_background(&w, a).await;
    append(&w, id, a, 0, 1, 2, &counts(1)).await;
    sqlx::query("UPDATE task SET status = 'cancelled', ended_at = now(), cancelled_by = 'test' WHERE id = $1").bind(task).execute(&w.pool).await.unwrap();
    expire(&w, id).await;
    let r = agent_run::recover_expired(&w.pool, 10, 5).await.unwrap();
    assert!(r.requeued.is_empty());
    assert_eq!(r.failed.iter().map(|x| x.id).collect::<Vec<_>>(), vec![id]);
    assert_eq!(msgs(&w, id).await, 0);
}

#[tokio::test]
async fn load_transcript_stops_at_the_first_gap() {
    let w = world().await;
    let a = Uuid::new_v4();
    let (id, _) = claimed_background(&w, a).await;
    append(&w, id, a, 0, 1, 5, &counts(1)).await;
    sqlx::query("DELETE FROM agent_run_message WHERE run_id = $1 AND seq = 3").bind(id).execute(&w.pool).await.unwrap();
    let (_, _, rows) = agent_run::load_transcript(&w.pool, id).await.unwrap();
    assert_eq!(rows.iter().map(|r| r.seq).collect::<Vec<_>>(), vec![1, 2]);
    // a hole right after the cut: the first row must be cut + 1
    let mut conn = w.pool.acquire().await.unwrap();
    agent_run::compact_transcript(&mut conn, id, a, 0, "S", 1, &counts(2)).await.unwrap();
    sqlx::query("DELETE FROM agent_run_message WHERE run_id = $1 AND seq = 2").bind(id).execute(&w.pool).await.unwrap();
    let (_, through, rows) = agent_run::load_transcript(&w.pool, id).await.unwrap();
    assert_eq!((through, rows.len()), (Some(1), 0));
    // an unknown run loads empty
    assert_eq!(agent_run::load_transcript(&w.pool, Uuid::new_v4()).await.unwrap(), (None, None, vec![]));
}

#[tokio::test]
async fn compaction_never_moves_the_cut_backwards() {
    let w = world().await;
    let a = Uuid::new_v4();
    let (id, _) = claimed_background(&w, a).await;
    append(&w, id, a, 0, 1, 5, &counts(1)).await;
    let mut conn = w.pool.acquire().await.unwrap();
    agent_run::compact_transcript(&mut conn, id, a, 0, "S1", 4, &counts(2)).await.unwrap();
    agent_run::compact_transcript(&mut conn, id, a, 0, "S2", 2, &counts(3)).await.unwrap();
    let (_, through, rows) = agent_run::load_transcript(&w.pool, id).await.unwrap();
    assert_eq!((through, rows.iter().map(|r| r.seq).collect::<Vec<_>>()), (Some(4), vec![5]));
    let (summary, compactions): (Option<String>, i32) =
        sqlx::query_as("SELECT transcript_summary, compactions FROM agent_run WHERE id = $1").bind(id).fetch_one(&w.pool).await.unwrap();
    assert_eq!((summary.as_deref(), compactions), (Some("S1"), 1), "a stale compaction changes neither the summary nor the count");
}

#[tokio::test]
async fn append_refuses_a_seq_overflow() {
    let w = world().await;
    let a = Uuid::new_v4();
    let (id, _) = claimed_background(&w, a).await;
    let c = json!([]);
    let mut conn = w.pool.acquire().await.unwrap();
    let rows = [("assistant", &c, None), ("assistant", &c, None)];
    let r = agent_run::append_transcript(&mut conn, id, a, 0, i32::MAX, &rows, &counts(1), None).await;
    assert!(r.is_err());
    assert_eq!(msgs(&w, id).await, 0);
}

// ---- nested runs (docs/specs/2026-11-24-v2-nested-agent-runs.md N2, N6) ----

async fn parent_and_child(w: &World) -> (Uuid, Uuid) {
    let parent = agent_run::insert(&w.pool, &new_run(w, RunStatus::Running, None), OWNER, LEASE, None).await.unwrap();
    let mut c = new_run(w, RunStatus::Running, None);
    c.run_depth = 1;
    c.parent_run_id = Some(parent);
    let child = agent_run::insert(&w.pool, &c, OWNER, LEASE, None).await.unwrap();
    (parent, child)
}

#[tokio::test]
async fn nesting_lineage_is_stored_and_read_back() {
    let w = world().await;
    let (parent, child) = parent_and_child(&w).await;
    let p = agent_run::get(&w.pool, parent).await.unwrap().unwrap();
    let c = agent_run::get(&w.pool, child).await.unwrap().unwrap();
    assert_eq!((p.run_depth, p.parent_run_id), (0, None), "a top-level run defaults to depth 0, no parent");
    assert_eq!((c.run_depth, c.parent_run_id), (1, Some(parent)));
    let listed = agent_run::list_page(&w.pool, &RunFilter::default(), None, 10).await.unwrap();
    assert_eq!(listed.iter().find(|r| r.id == child).map(|r| (r.run_depth, r.parent_run_id)), Some((1, Some(parent))));
    let neg = sqlx::query("UPDATE agent_run SET run_depth = -1 WHERE id = $1").bind(child).execute(&w.pool).await;
    assert!(neg.is_err(), "run_depth >= 0 is a CHECK");
}

#[tokio::test]
async fn deleting_a_parent_run_nulls_the_childs_parent() {
    let w = world().await;
    let (parent, child) = parent_and_child(&w).await;
    sqlx::query("DELETE FROM agent_run WHERE id = $1").bind(parent).execute(&w.pool).await.unwrap();
    let c = agent_run::get(&w.pool, child).await.unwrap().unwrap();
    assert_eq!((c.run_depth, c.parent_run_id), (1, None), "the child survives with its depth and no parent");
}

#[tokio::test]
async fn conversation_erase_removes_parent_and_child_runs() {
    let w = world().await;
    let (parent, child) = parent_and_child(&w).await;
    kubeclaw_store::conversation::erase(&w.pool, "c1", "room").await.unwrap().expect("erased");
    assert!(agent_run::get(&w.pool, parent).await.unwrap().is_none());
    assert!(agent_run::get(&w.pool, child).await.unwrap().is_none());
}

#[tokio::test]
async fn principal_erase_removes_parent_and_child_runs() {
    let w = world().await;
    let (parent, child) = parent_and_child(&w).await;
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#).bind(w.user).execute(&w.pool).await.unwrap();
    let admin = insert_user(&w.pool, "admin", None, "active").await;
    let c = kubeclaw_store::principal_erase::erase_principal_rows(&w.pool, w.user, kubeclaw_store::PrincipalId(admin), "admin").await.unwrap();
    assert_eq!(c.agent_runs_removed, 2);
    assert!(agent_run::get(&w.pool, parent).await.unwrap().is_none());
    assert!(agent_run::get(&w.pool, child).await.unwrap().is_none());
}
