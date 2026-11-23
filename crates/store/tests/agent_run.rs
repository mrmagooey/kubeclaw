//! Migration 0072 `agent_run` and `kubeclaw_store::agent_run` (docs/specs/2026-11-21-v2-subagents.md 4.7).

use kubeclaw_store::agent_run::{self, NewRun, RunCounts, RunFilter, RunStatus, StartedBy};
use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
use sqlx::PgPool;
use uuid::Uuid;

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
    let id = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Pending, Some(task)), agent_run::PLACEHOLDER_OWNER, agent_run::PLACEHOLDER_LEASE).await.unwrap();
    let row = agent_run::get(&w.pool, id).await.unwrap().unwrap();
    assert_eq!((row.status.as_str(), row.started_at.is_none()), ("pending", true));

    let (a, b) = tokio::join!(agent_run::claim_pending(&w.pool, 10, agent_run::PLACEHOLDER_OWNER, agent_run::PLACEHOLDER_LEASE), agent_run::claim_pending(&w.pool, 10, agent_run::PLACEHOLDER_OWNER, agent_run::PLACEHOLDER_LEASE));
    let (a, b) = (a.unwrap(), b.unwrap());
    assert_eq!(a.len() + b.len(), 1, "two concurrent claims yield exactly one row in total");
    let claimed = a.into_iter().chain(b).next().unwrap();
    assert_eq!((claimed.id, claimed.status.as_str()), (id, "running"));
    assert!(claimed.started_at.is_some());
    assert!(agent_run::claim_pending(&w.pool, 10, agent_run::PLACEHOLDER_OWNER, agent_run::PLACEHOLDER_LEASE).await.unwrap().is_empty(), "a running row is not claimed again");
}

#[tokio::test]
async fn claim_skips_rows_whose_task_is_not_running() {
    let w = world().await;
    let done = agent_task(&w, "cancelled").await;
    let live = agent_task(&w, "running").await;
    let skipped = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Pending, Some(done)), agent_run::PLACEHOLDER_OWNER, agent_run::PLACEHOLDER_LEASE).await.unwrap();
    let taken = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Pending, Some(live)), agent_run::PLACEHOLDER_OWNER, agent_run::PLACEHOLDER_LEASE).await.unwrap();
    let got = agent_run::claim_pending(&w.pool, 10, agent_run::PLACEHOLDER_OWNER, agent_run::PLACEHOLDER_LEASE).await.unwrap();
    assert_eq!(got.iter().map(|r| r.id).collect::<Vec<_>>(), vec![taken]);
    assert_eq!(agent_run::get(&w.pool, skipped).await.unwrap().unwrap().status, "pending");
    // The limit is honoured too.
    let t2 = agent_task(&w, "running").await;
    let t3 = agent_task(&w, "running").await;
    agent_run::insert(&w.pool, &new_run(&w, RunStatus::Pending, Some(t2)), agent_run::PLACEHOLDER_OWNER, agent_run::PLACEHOLDER_LEASE).await.unwrap();
    agent_run::insert(&w.pool, &new_run(&w, RunStatus::Pending, Some(t3)), agent_run::PLACEHOLDER_OWNER, agent_run::PLACEHOLDER_LEASE).await.unwrap();
    assert_eq!(agent_run::claim_pending(&w.pool, 1, agent_run::PLACEHOLDER_OWNER, agent_run::PLACEHOLDER_LEASE).await.unwrap().len(), 1);
}

#[tokio::test]
async fn finish_only_from_running() {
    let w = world().await;
    let id = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Running, None), agent_run::PLACEHOLDER_OWNER, agent_run::PLACEHOLDER_LEASE).await.unwrap();
    let counts = RunCounts { iterations: 3, tool_calls: 5, model_calls: 4, input_tokens: 100, output_tokens: 50 };
    let long = "x".repeat(3000);
    assert!(agent_run::finish(&w.pool, id, agent_run::PLACEHOLDER_OWNER, RunStatus::Completed, &counts, &long).await.unwrap());
    let row = agent_run::get(&w.pool, id).await.unwrap().unwrap();
    assert_eq!((row.status.as_str(), row.iterations, row.tool_calls, row.model_calls), ("completed", 3, 5, 4));
    assert_eq!((row.input_tokens, row.output_tokens, row.result_preview.chars().count()), (100, 50, 2000));
    assert!(row.ended_at.is_some());
    // A finished run is never revived or re-finished.
    assert!(!agent_run::finish(&w.pool, id, agent_run::PLACEHOLDER_OWNER, RunStatus::Failed, &RunCounts::default(), "late").await.unwrap());
    assert_eq!(agent_run::get(&w.pool, id).await.unwrap().unwrap().status, "completed");
    // A pending run ends through `finish_pending` (cancelled before it started).
    let task = agent_task(&w, "running").await;
    let p = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Pending, Some(task)), agent_run::PLACEHOLDER_OWNER, agent_run::PLACEHOLDER_LEASE).await.unwrap();
    assert!(agent_run::finish_pending(&w.pool, p, RunStatus::Cancelled, &RunCounts::default(), "").await.unwrap());
    assert!(!agent_run::finish(&w.pool, p, agent_run::PLACEHOLDER_OWNER, RunStatus::Failed, &RunCounts::default(), "").await.unwrap(), "an ended row stays ended");
    // finish with a non-terminal status is a programming error.
    let q = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Running, None), agent_run::PLACEHOLDER_OWNER, agent_run::PLACEHOLDER_LEASE).await.unwrap();
    assert!(agent_run::finish(&w.pool, q, agent_run::PLACEHOLDER_OWNER, RunStatus::Running, &RunCounts::default(), "").await.is_err());
}

#[tokio::test]
async fn deleting_the_conversation_deletes_its_runs() {
    let w = world().await;
    let id = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Running, None), agent_run::PLACEHOLDER_OWNER, agent_run::PLACEHOLDER_LEASE).await.unwrap();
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
async fn fail_running_at_startup_leaves_pending() {
    let w = world().await;
    let task = agent_task(&w, "running").await;
    let pending = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Pending, Some(task)), agent_run::PLACEHOLDER_OWNER, agent_run::PLACEHOLDER_LEASE).await.unwrap();
    let running = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Running, None), agent_run::PLACEHOLDER_OWNER, agent_run::PLACEHOLDER_LEASE).await.unwrap();
    let finished = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Running, None), agent_run::PLACEHOLDER_OWNER, agent_run::PLACEHOLDER_LEASE).await.unwrap();
    agent_run::finish(&w.pool, finished, agent_run::PLACEHOLDER_OWNER, RunStatus::Completed, &RunCounts::default(), "ok").await.unwrap();

    // The cutoff is the current process's start: `running` is this process's own when it started after it.
    let cutoff = chrono::Utc::now();
    let own = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Running, None), agent_run::PLACEHOLDER_OWNER, agent_run::PLACEHOLDER_LEASE).await.unwrap();
    sqlx::query("UPDATE agent_run SET started_at = $2 WHERE id = $1").bind(running).bind(cutoff - chrono::Duration::minutes(5)).execute(&w.pool).await.unwrap();
    sqlx::query("UPDATE agent_run SET started_at = $2 WHERE id = $1").bind(own).bind(cutoff + chrono::Duration::seconds(5)).execute(&w.pool).await.unwrap();

    let before = agent_run::running_started_before(&w.pool, cutoff).await.unwrap();
    assert_eq!(before.iter().map(|r| r.id).collect::<Vec<_>>(), vec![running], "only the previous process's run is listed");
    let failed = agent_run::fail_running_at_startup(&w.pool, cutoff).await.unwrap();
    assert_eq!(failed.iter().map(|r| r.id).collect::<Vec<_>>(), vec![running]);
    assert_eq!(failed[0].status, "failed");
    assert_eq!(agent_run::get(&w.pool, own).await.unwrap().unwrap().status, "running", "a run started after the cutoff survives");
    assert_eq!(agent_run::get(&w.pool, pending).await.unwrap().unwrap().status, "pending");
    assert_eq!(agent_run::get(&w.pool, finished).await.unwrap().unwrap().status, "completed");
    assert!(agent_run::fail_running_at_startup(&w.pool, cutoff).await.unwrap().is_empty(), "idempotent");
}

#[tokio::test]
async fn list_page_is_keyset_newest_first_and_filters() {
    let w = world().await;
    let bob = insert_user(&w.pool, "bob", None, "active").await;
    let mut ids = Vec::new();
    for _ in 0..3 {
        ids.push(agent_run::insert(&w.pool, &new_run(&w, RunStatus::Running, None), agent_run::PLACEHOLDER_OWNER, agent_run::PLACEHOLDER_LEASE).await.unwrap());
    }
    let mut other = new_run(&w, RunStatus::Running, None);
    other.principal = bob;
    other.conversation_id = sqlx::query_scalar(
        "INSERT INTO conversation (id, channel_instance_id, conversation_ref) VALUES (gen_random_uuid(), 'c1', 'r2') RETURNING id",
    ).fetch_one(&w.pool).await.unwrap();
    agent_run::insert(&w.pool, &other, agent_run::PLACEHOLDER_OWNER, agent_run::PLACEHOLDER_LEASE).await.unwrap();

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
    let err = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Pending, None), agent_run::PLACEHOLDER_OWNER, agent_run::PLACEHOLDER_LEASE).await.unwrap_err();
    assert!(err.to_string().contains("needs a task_id"), "{err}");
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM agent_run").fetch_one(&w.pool).await.unwrap();
    assert_eq!(n, 0);
    let task = agent_task(&w, "running").await;
    assert!(agent_run::insert(&w.pool, &new_run(&w, RunStatus::Pending, Some(task)), agent_run::PLACEHOLDER_OWNER, agent_run::PLACEHOLDER_LEASE).await.is_ok());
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
    let p_live = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Pending, Some(live)), agent_run::PLACEHOLDER_OWNER, agent_run::PLACEHOLDER_LEASE).await.unwrap();
    let p_cancelled = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Pending, Some(cancelled)), agent_run::PLACEHOLDER_OWNER, agent_run::PLACEHOLDER_LEASE).await.unwrap();
    let p_timed = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Pending, Some(timed)), agent_run::PLACEHOLDER_OWNER, agent_run::PLACEHOLDER_LEASE).await.unwrap();
    let p_erased = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Pending, Some(erased)), agent_run::PLACEHOLDER_OWNER, agent_run::PLACEHOLDER_LEASE).await.unwrap();
    let running = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Running, None), agent_run::PLACEHOLDER_OWNER, agent_run::PLACEHOLDER_LEASE).await.unwrap();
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
    let id = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Running, None), agent_run::PLACEHOLDER_OWNER, agent_run::PLACEHOLDER_LEASE).await.unwrap();
    // A live row shows no preview yet; its task text can be set.
    assert!(!agent_run::set_result_preview(&w.pool, id, None, "early").await.unwrap());
    assert!(agent_run::set_task_text(&w.pool, id, agent_run::PLACEHOLDER_OWNER, "the task").await.unwrap());
    assert!(agent_run::finish(&w.pool, id, agent_run::PLACEHOLDER_OWNER, RunStatus::Completed, &RunCounts::default(), "").await.unwrap());
    assert!(!agent_run::set_task_text(&w.pool, id, agent_run::PLACEHOLDER_OWNER, "late").await.unwrap(), "an ended row keeps its task text");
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
    let id = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Pending, Some(task)), agent_run::PLACEHOLDER_OWNER, agent_run::PLACEHOLDER_LEASE).await.unwrap();
    assert!(agent_run::claim_pending(&w.pool, 10, agent_run::PLACEHOLDER_OWNER, agent_run::PLACEHOLDER_LEASE).await.unwrap().iter().any(|r| r.id == id));
    // The follow-up delivered before the run was finished: a background row takes the preview while still running.
    assert!(agent_run::set_result_preview(&w.pool, id, Some(agent_run::PLACEHOLDER_OWNER), "guarded").await.unwrap());
    assert!(agent_run::finish(&w.pool, id, agent_run::PLACEHOLDER_OWNER, RunStatus::Completed, &RunCounts::default(), "").await.unwrap());
    let row = agent_run::get(&w.pool, id).await.unwrap().unwrap();
    assert_eq!((row.status.as_str(), row.result_preview.as_str()), ("completed", "guarded"));
}

#[tokio::test]
async fn finish_with_a_fixed_text_still_overwrites() {
    let w = world().await;
    let task = agent_task(&w, "running").await;
    let id = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Pending, Some(task)), agent_run::PLACEHOLDER_OWNER, agent_run::PLACEHOLDER_LEASE).await.unwrap();
    assert!(agent_run::claim_pending(&w.pool, 10, agent_run::PLACEHOLDER_OWNER, agent_run::PLACEHOLDER_LEASE).await.unwrap().iter().any(|r| r.id == id));
    assert!(agent_run::set_result_preview(&w.pool, id, Some(agent_run::PLACEHOLDER_OWNER), "guarded").await.unwrap());
    assert!(agent_run::finish(&w.pool, id, agent_run::PLACEHOLDER_OWNER, RunStatus::Failed, &RunCounts::default(), "the run failed").await.unwrap());
    let row = agent_run::get(&w.pool, id).await.unwrap().unwrap();
    assert_eq!(row.result_preview, "the run failed");
}

#[tokio::test]
async fn attachments_default_empty() {
    use kubeclaw_store::agent_run::RunAttachment;
    let w = world().await;
    let plain = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Running, None), agent_run::PLACEHOLDER_OWNER, agent_run::PLACEHOLDER_LEASE).await.unwrap();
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
    let id = agent_run::insert(&w.pool, &run, agent_run::PLACEHOLDER_OWNER, agent_run::PLACEHOLDER_LEASE).await.unwrap();
    let got = agent_run::get(&w.pool, id).await.unwrap().unwrap().attachments;
    assert_eq!(got[0]["handle"], "att_aaaaaaaaaaaa");
    assert_eq!(got[0]["name"], serde_json::Value::Null);
}

#[tokio::test]
async fn started_by_defaults_to_model() {
    let w = world().await;
    let plain = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Running, None), agent_run::PLACEHOLDER_OWNER, agent_run::PLACEHOLDER_LEASE).await.unwrap();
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
    let id = agent_run::insert(&w.pool, &run, agent_run::PLACEHOLDER_OWNER, agent_run::PLACEHOLDER_LEASE).await.unwrap();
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
    assert!(agent_run::insert(&w.pool, &run, agent_run::PLACEHOLDER_OWNER, agent_run::PLACEHOLDER_LEASE).await.is_err(), "capability without a via is refused");
    let mut run = new_run(&w, RunStatus::Running, None);
    run.started_via = Some("capability:echo".into());
    assert!(agent_run::insert(&w.pool, &run, agent_run::PLACEHOLDER_OWNER, agent_run::PLACEHOLDER_LEASE).await.is_err(), "a model run with a via is refused");
    // Positive control: the consistent pairs insert.
    let mut ok = new_run(&w, RunStatus::Running, None);
    ok.started_by = StartedBy::Capability;
    ok.started_via = Some("capability:echo".into());
    agent_run::insert(&w.pool, &ok, agent_run::PLACEHOLDER_OWNER, agent_run::PLACEHOLDER_LEASE).await.unwrap();
    agent_run::insert(&w.pool, &new_run(&w, RunStatus::Running, None), agent_run::PLACEHOLDER_OWNER, agent_run::PLACEHOLDER_LEASE).await.unwrap();
}

#[tokio::test]
async fn started_via_must_carry_the_capability_prefix_and_a_name() {
    let w = world().await;
    for bad in ["echo", "capability:", "Capability:echo", "tool:echo", ""] {
        let mut run = new_run(&w, RunStatus::Running, None);
        run.started_by = StartedBy::Capability;
        run.started_via = Some(bad.into());
        assert!(agent_run::insert(&w.pool, &run, agent_run::PLACEHOLDER_OWNER, agent_run::PLACEHOLDER_LEASE).await.is_err(), "{bad:?} is refused");
    }
    let mut ok = new_run(&w, RunStatus::Running, None);
    ok.started_by = StartedBy::Capability;
    ok.started_via = Some("capability:echo".into());
    agent_run::insert(&w.pool, &ok, agent_run::PLACEHOLDER_OWNER, agent_run::PLACEHOLDER_LEASE).await.unwrap();
}

const LEASE: std::time::Duration = std::time::Duration::from_secs(60);

async fn running(w: &World, owner: Uuid) -> Uuid {
    agent_run::insert(&w.pool, &new_run(w, RunStatus::Running, None), owner, LEASE).await.unwrap()
}

/// A claimed background row (`mode = background`, task running) owned by `owner`.
async fn claimed_background(w: &World, owner: Uuid) -> (Uuid, Uuid) {
    let task = agent_task(w, "running").await;
    let id = agent_run::insert(&w.pool, &new_run(w, RunStatus::Pending, Some(task)), agent_run::PLACEHOLDER_OWNER, LEASE).await.unwrap();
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
    let p = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Pending, Some(task)), me, LEASE).await.unwrap();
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
    agent_run::finish(&w.pool, ended, a, RunStatus::Completed, &RunCounts::default(), "").await.unwrap();
    sqlx::query("UPDATE agent_run SET lease_until = now() + interval '1 second' WHERE id = ANY($1)").bind(vec![mine, ended, theirs]).execute(&w.pool).await.unwrap();
    let got = agent_run::renew_leases(&w.pool, a, LEASE).await.unwrap();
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
    agent_run::finish(&w.pool, ended, a, RunStatus::Completed, &RunCounts::default(), "done").await.unwrap();
    expire(&w, ended).await;
    let task = agent_task(&w, "running").await;
    let pending = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Pending, Some(task)), agent_run::PLACEHOLDER_OWNER, LEASE).await.unwrap();

    let got = agent_run::recover_expired(&w.pool, 10).await.unwrap();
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
    assert!(agent_run::recover_expired(&w.pool, 10).await.unwrap().is_empty(), "idempotent");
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
    assert_eq!(agent_run::recover_expired(&w.pool, 2).await.unwrap().len(), 2, "LIMIT");
    // Two concurrent recovers never take the same row.
    let (x, y) = tokio::join!(agent_run::recover_expired(&w.pool, 10), agent_run::recover_expired(&w.pool, 10));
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
    let got = agent_run::recover_expired(&w.pool, 10).await.unwrap();
    assert_eq!(got.iter().map(|r| r.id).collect::<Vec<_>>(), vec![free]);
    tx.rollback().await.unwrap();
    assert_eq!(agent_run::recover_expired(&w.pool, 10).await.unwrap().len(), 1);
}

#[tokio::test]
async fn finish_is_fenced_by_the_owner_and_pending_rows_use_finish_pending() {
    let w = world().await;
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    let id = running(&w, a).await;
    let c = RunCounts::default();
    assert!(!agent_run::finish(&w.pool, id, b, RunStatus::Completed, &c, "").await.unwrap(), "foreign owner: no-op");
    assert_eq!(agent_run::get(&w.pool, id).await.unwrap().unwrap().status, "running");
    assert!(agent_run::finish(&w.pool, id, a, RunStatus::Completed, &c, "").await.unwrap(), "own owner");
    // A recovered row (owner cleared) cannot be finished by its former owner.
    let r = running(&w, a).await;
    expire(&w, r).await;
    agent_run::recover_expired(&w.pool, 10).await.unwrap();
    assert!(!agent_run::finish(&w.pool, r, a, RunStatus::Completed, &c, "").await.unwrap());
    // `finish` never ends a pending row (no owner); `finish_pending` ends only a pending one.
    let task = agent_task(&w, "running").await;
    let p = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Pending, Some(task)), agent_run::PLACEHOLDER_OWNER, LEASE).await.unwrap();
    assert!(!agent_run::finish(&w.pool, p, a, RunStatus::Cancelled, &c, "").await.unwrap());
    assert_eq!(agent_run::get(&w.pool, p).await.unwrap().unwrap().status, "pending");
    assert!(agent_run::finish_pending(&w.pool, p, RunStatus::Cancelled, &c, "").await.unwrap());
    let u = running(&w, b).await;
    assert!(!agent_run::finish_pending(&w.pool, u, RunStatus::Failed, &c, "x").await.unwrap(), "finish_pending never ends a running row");
    assert_eq!(agent_run::get(&w.pool, u).await.unwrap().unwrap().status, "running");
}

#[tokio::test]
async fn set_task_text_is_fenced_by_the_owner() {
    let w = world().await;
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    let id = running(&w, a).await;
    assert!(!agent_run::set_task_text(&w.pool, id, b, "no").await.unwrap());
    assert!(agent_run::set_task_text(&w.pool, id, a, "yes").await.unwrap());
    assert_eq!(agent_run::get(&w.pool, id).await.unwrap().unwrap().task_text, "yes");
}

#[tokio::test]
async fn set_result_preview_owner_rules() {
    let w = world().await;
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    // Running background, own owner: writes. Foreign: no-op.
    let (bg, _) = claimed_background(&w, a).await;
    assert!(!agent_run::set_result_preview(&w.pool, bg, Some(b), "foreign").await.unwrap());
    assert!(agent_run::set_result_preview(&w.pool, bg, Some(a), "own").await.unwrap());
    assert_eq!(agent_run::get(&w.pool, bg).await.unwrap().unwrap().result_preview, "own");
    // Running foreground: no-op even for its owner.
    let fg = running(&w, a).await;
    assert!(!agent_run::set_result_preview(&w.pool, fg, Some(a), "early").await.unwrap());
    // Ended, whoever owned it (or recovered with no owner): writes.
    agent_run::finish(&w.pool, fg, a, RunStatus::Completed, &RunCounts::default(), "").await.unwrap();
    assert!(agent_run::set_result_preview(&w.pool, fg, Some(b), "post-end").await.unwrap());
    assert_eq!(agent_run::get(&w.pool, fg).await.unwrap().unwrap().result_preview, "post-end");
    expire(&w, bg).await;
    agent_run::recover_expired(&w.pool, 10).await.unwrap();
    assert!(agent_run::set_result_preview(&w.pool, bg, Some(a), "after recovery").await.unwrap());
}

#[tokio::test]
async fn ended_runs_with_a_running_task_are_swept_after_the_grace() {
    let w = world().await;
    let a = Uuid::new_v4();
    let grace = std::time::Duration::from_secs(60);
    let c = RunCounts::default();
    // Old ended background row, task still running: listed with its status.
    let (old, old_task) = claimed_background(&w, a).await;
    agent_run::finish(&w.pool, old, a, RunStatus::Completed, &c, "").await.unwrap();
    sqlx::query("UPDATE agent_run SET ended_at = now() - interval '2 minutes' WHERE id = $1").bind(old).execute(&w.pool).await.unwrap();
    // Recovered row: status failed.
    let (rec, rec_task) = claimed_background(&w, a).await;
    expire(&w, rec).await;
    agent_run::recover_expired(&w.pool, 10).await.unwrap();
    sqlx::query("UPDATE agent_run SET ended_at = now() - interval '2 minutes' WHERE id = $1").bind(rec).execute(&w.pool).await.unwrap();
    // Within the grace: not listed. Task already ended: not listed. Still running: not listed. Foreground: not listed.
    let (fresh, _) = claimed_background(&w, a).await;
    agent_run::finish(&w.pool, fresh, a, RunStatus::Completed, &c, "").await.unwrap();
    let (done, done_task) = claimed_background(&w, a).await;
    agent_run::finish(&w.pool, done, a, RunStatus::Completed, &c, "").await.unwrap();
    sqlx::query("UPDATE agent_run SET ended_at = now() - interval '2 minutes' WHERE id = $1").bind(done).execute(&w.pool).await.unwrap();
    sqlx::query("UPDATE task SET status = 'cancelled', ended_at = now(), cancelled_by = 'test' WHERE id = $1").bind(done_task).execute(&w.pool).await.unwrap();
    let (live, _) = claimed_background(&w, a).await;
    let fg = running(&w, a).await;
    agent_run::finish(&w.pool, fg, a, RunStatus::Completed, &c, "").await.unwrap();
    sqlx::query("UPDATE agent_run SET ended_at = now() - interval '2 minutes' WHERE id = ANY($1)").bind(vec![fg, live]).execute(&w.pool).await.unwrap();

    let mut got = agent_run::ended_runs_with_running_task(&w.pool, grace, 10).await.unwrap();
    got.sort_by_key(|r| r.run_id);
    let mut want = vec![
        agent_run::EndedRunOpenTask { run_id: old, task_id: old_task, status: "completed".into(), recovered: false },
        agent_run::EndedRunOpenTask { run_id: rec, task_id: rec_task, status: "failed".into(), recovered: true },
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
    agent_run::recover_expired(&w.pool, 10).await.unwrap();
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
    assert_eq!(agent_run::renew_leases(&w.pool, a, LEASE).await.unwrap(), vec![first]);
    assert!(agent_run::recover_expired(&w.pool, 10).await.unwrap().is_empty(), "the renew won");
    assert_eq!(agent_run::get(&w.pool, first).await.unwrap().unwrap().status, "running");
    // Recover commits first: the renew finds no running row of the owner.
    let second = running(&w, a).await;
    expire(&w, second).await;
    let got = agent_run::recover_expired(&w.pool, 10).await.unwrap();
    assert_eq!(got.iter().map(|r| r.id).collect::<Vec<_>>(), vec![second]);
    let renewed = agent_run::renew_leases(&w.pool, a, LEASE).await.unwrap();
    assert!(!renewed.contains(&second), "the recover won; the renew is a no-op for that row");
    assert_eq!(agent_run::get(&w.pool, second).await.unwrap().unwrap().status, "failed");
    // Concurrent: exactly one of the two outcomes, never both and never a revived row.
    for _ in 0..10 {
        let id = running(&w, a).await;
        expire(&w, id).await;
        let (r, c) = tokio::join!(agent_run::renew_leases(&w.pool, a, LEASE), agent_run::recover_expired(&w.pool, 10));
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
    assert_eq!(agent_run::renew_leases(&w.pool, a, LEASE).await.unwrap(), vec![id]);
    let secs = (agent_run::get(&w.pool, id).await.unwrap().unwrap().lease_until.unwrap() - chrono::Utc::now()).num_seconds();
    assert!(secs > 50, "a NULL lease becomes now + lease");
    assert!(agent_run::recover_expired(&w.pool, 10).await.unwrap().is_empty());
}
