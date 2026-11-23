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
    let id = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Pending, Some(task))).await.unwrap();
    let row = agent_run::get(&w.pool, id).await.unwrap().unwrap();
    assert_eq!((row.status.as_str(), row.started_at.is_none()), ("pending", true));

    let (a, b) = tokio::join!(agent_run::claim_pending(&w.pool, 10), agent_run::claim_pending(&w.pool, 10));
    let (a, b) = (a.unwrap(), b.unwrap());
    assert_eq!(a.len() + b.len(), 1, "two concurrent claims yield exactly one row in total");
    let claimed = a.into_iter().chain(b).next().unwrap();
    assert_eq!((claimed.id, claimed.status.as_str()), (id, "running"));
    assert!(claimed.started_at.is_some());
    assert!(agent_run::claim_pending(&w.pool, 10).await.unwrap().is_empty(), "a running row is not claimed again");
}

#[tokio::test]
async fn claim_skips_rows_whose_task_is_not_running() {
    let w = world().await;
    let done = agent_task(&w, "cancelled").await;
    let live = agent_task(&w, "running").await;
    let skipped = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Pending, Some(done))).await.unwrap();
    let taken = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Pending, Some(live))).await.unwrap();
    let got = agent_run::claim_pending(&w.pool, 10).await.unwrap();
    assert_eq!(got.iter().map(|r| r.id).collect::<Vec<_>>(), vec![taken]);
    assert_eq!(agent_run::get(&w.pool, skipped).await.unwrap().unwrap().status, "pending");
    // The limit is honoured too.
    let t2 = agent_task(&w, "running").await;
    let t3 = agent_task(&w, "running").await;
    agent_run::insert(&w.pool, &new_run(&w, RunStatus::Pending, Some(t2))).await.unwrap();
    agent_run::insert(&w.pool, &new_run(&w, RunStatus::Pending, Some(t3))).await.unwrap();
    assert_eq!(agent_run::claim_pending(&w.pool, 1).await.unwrap().len(), 1);
}

#[tokio::test]
async fn finish_only_from_pending_or_running() {
    let w = world().await;
    let id = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Running, None)).await.unwrap();
    let counts = RunCounts { iterations: 3, tool_calls: 5, model_calls: 4, input_tokens: 100, output_tokens: 50 };
    let long = "x".repeat(3000);
    assert!(agent_run::finish(&w.pool, id, RunStatus::Completed, &counts, &long).await.unwrap());
    let row = agent_run::get(&w.pool, id).await.unwrap().unwrap();
    assert_eq!((row.status.as_str(), row.iterations, row.tool_calls, row.model_calls), ("completed", 3, 5, 4));
    assert_eq!((row.input_tokens, row.output_tokens, row.result_preview.chars().count()), (100, 50, 2000));
    assert!(row.ended_at.is_some());
    // A finished run is never revived or re-finished.
    assert!(!agent_run::finish(&w.pool, id, RunStatus::Failed, &RunCounts::default(), "late").await.unwrap());
    assert_eq!(agent_run::get(&w.pool, id).await.unwrap().unwrap().status, "completed");
    // A pending run can end directly (cancelled before it started).
    let task = agent_task(&w, "running").await;
    let p = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Pending, Some(task))).await.unwrap();
    assert!(agent_run::finish(&w.pool, p, RunStatus::Cancelled, &RunCounts::default(), "").await.unwrap());
    // finish with a non-terminal status is a programming error.
    let q = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Running, None)).await.unwrap();
    assert!(agent_run::finish(&w.pool, q, RunStatus::Running, &RunCounts::default(), "").await.is_err());
}

#[tokio::test]
async fn deleting_the_conversation_deletes_its_runs() {
    let w = world().await;
    let id = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Running, None)).await.unwrap();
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
    let pending = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Pending, Some(task))).await.unwrap();
    let running = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Running, None)).await.unwrap();
    let finished = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Running, None)).await.unwrap();
    agent_run::finish(&w.pool, finished, RunStatus::Completed, &RunCounts::default(), "ok").await.unwrap();

    // The cutoff is the current process's start: `running` is this process's own when it started after it.
    let cutoff = chrono::Utc::now();
    let own = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Running, None)).await.unwrap();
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
        ids.push(agent_run::insert(&w.pool, &new_run(&w, RunStatus::Running, None)).await.unwrap());
    }
    let mut other = new_run(&w, RunStatus::Running, None);
    other.principal = bob;
    other.conversation_id = sqlx::query_scalar(
        "INSERT INTO conversation (id, channel_instance_id, conversation_ref) VALUES (gen_random_uuid(), 'c1', 'r2') RETURNING id",
    ).fetch_one(&w.pool).await.unwrap();
    agent_run::insert(&w.pool, &other).await.unwrap();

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
    let err = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Pending, None)).await.unwrap_err();
    assert!(err.to_string().contains("needs a task_id"), "{err}");
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM agent_run").fetch_one(&w.pool).await.unwrap();
    assert_eq!(n, 0);
    let task = agent_task(&w, "running").await;
    assert!(agent_run::insert(&w.pool, &new_run(&w, RunStatus::Pending, Some(task))).await.is_ok());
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
    let p_live = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Pending, Some(live))).await.unwrap();
    let p_cancelled = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Pending, Some(cancelled))).await.unwrap();
    let p_timed = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Pending, Some(timed))).await.unwrap();
    let p_erased = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Pending, Some(erased))).await.unwrap();
    let running = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Running, None)).await.unwrap();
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
    let id = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Running, None)).await.unwrap();
    // A live row shows no preview yet; its task text can be set.
    assert!(!agent_run::set_result_preview(&w.pool, id, "early").await.unwrap());
    assert!(agent_run::set_task_text(&w.pool, id, "the task").await.unwrap());
    assert!(agent_run::finish(&w.pool, id, RunStatus::Completed, &RunCounts::default(), "").await.unwrap());
    assert!(!agent_run::set_task_text(&w.pool, id, "late").await.unwrap(), "an ended row keeps its task text");
    assert!(agent_run::set_result_preview(&w.pool, id, &"é".repeat(3000)).await.unwrap());
    let row = agent_run::get(&w.pool, id).await.unwrap().unwrap();
    assert_eq!((row.task_text.as_str(), row.result_preview.chars().count()), ("the task", 2000));
    // Principal erasure deletes the run row (no marker is ever written into it), so a late preview write finds nothing and
    // never resurrects or overwrites an erased run.
    sqlx::query("DELETE FROM agent_run WHERE principal = $1").bind(w.user).execute(&w.pool).await.unwrap();
    assert!(!agent_run::set_result_preview(&w.pool, id, "late").await.unwrap());
    assert!(agent_run::get(&w.pool, id).await.unwrap().is_none());
}

#[tokio::test]
async fn finish_keeps_a_guarded_preview_written_first() {
    let w = world().await;
    let task = agent_task(&w, "running").await;
    let id = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Pending, Some(task))).await.unwrap();
    assert!(agent_run::claim_pending(&w.pool, 10).await.unwrap().iter().any(|r| r.id == id));
    // The follow-up delivered before the run was finished: a background row takes the preview while still running.
    assert!(agent_run::set_result_preview(&w.pool, id, "guarded").await.unwrap());
    assert!(agent_run::finish(&w.pool, id, RunStatus::Completed, &RunCounts::default(), "").await.unwrap());
    let row = agent_run::get(&w.pool, id).await.unwrap().unwrap();
    assert_eq!((row.status.as_str(), row.result_preview.as_str()), ("completed", "guarded"));
}

#[tokio::test]
async fn finish_with_a_fixed_text_still_overwrites() {
    let w = world().await;
    let task = agent_task(&w, "running").await;
    let id = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Pending, Some(task))).await.unwrap();
    assert!(agent_run::set_result_preview(&w.pool, id, "guarded").await.unwrap());
    assert!(agent_run::finish(&w.pool, id, RunStatus::Failed, &RunCounts::default(), "the run failed").await.unwrap());
    let row = agent_run::get(&w.pool, id).await.unwrap().unwrap();
    assert_eq!(row.result_preview, "the run failed");
}

#[tokio::test]
async fn attachments_default_empty() {
    use kubeclaw_store::agent_run::RunAttachment;
    let w = world().await;
    let plain = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Running, None)).await.unwrap();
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
    let id = agent_run::insert(&w.pool, &run).await.unwrap();
    let got = agent_run::get(&w.pool, id).await.unwrap().unwrap().attachments;
    assert_eq!(got[0]["handle"], "att_aaaaaaaaaaaa");
    assert_eq!(got[0]["name"], serde_json::Value::Null);
}

#[tokio::test]
async fn started_by_defaults_to_model() {
    let w = world().await;
    let plain = agent_run::insert(&w.pool, &new_run(&w, RunStatus::Running, None)).await.unwrap();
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
    let id = agent_run::insert(&w.pool, &run).await.unwrap();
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
    assert!(agent_run::insert(&w.pool, &run).await.is_err(), "capability without a via is refused");
    let mut run = new_run(&w, RunStatus::Running, None);
    run.started_via = Some("capability:echo".into());
    assert!(agent_run::insert(&w.pool, &run).await.is_err(), "a model run with a via is refused");
    // Positive control: the consistent pairs insert.
    let mut ok = new_run(&w, RunStatus::Running, None);
    ok.started_by = StartedBy::Capability;
    ok.started_via = Some("capability:echo".into());
    agent_run::insert(&w.pool, &ok).await.unwrap();
    agent_run::insert(&w.pool, &new_run(&w, RunStatus::Running, None)).await.unwrap();
}

#[tokio::test]
async fn started_via_must_carry_the_capability_prefix_and_a_name() {
    let w = world().await;
    for bad in ["echo", "capability:", "Capability:echo", "tool:echo", ""] {
        let mut run = new_run(&w, RunStatus::Running, None);
        run.started_by = StartedBy::Capability;
        run.started_via = Some(bad.into());
        assert!(agent_run::insert(&w.pool, &run).await.is_err(), "{bad:?} is refused");
    }
    let mut ok = new_run(&w, RunStatus::Running, None);
    ok.started_by = StartedBy::Capability;
    ok.started_via = Some("capability:echo".into());
    agent_run::insert(&w.pool, &ok).await.unwrap();
}
