//! HA-D7 background Job supervision: reconcile and reap sort rows into the replica's own (every replica), a live peer's (skipped) and a
//! dead or absent supervisor's (the leader adopts by compare-and-set on `task.supervisor_instance`).
mod common;

use async_trait::async_trait;
use common::*;
use kubeclaw_coordinator::config::{BackgroundConfig, CoordinatorMode};
use kubeclaw_coordinator::jobs::{BgObservation, JobResult};
use kubeclaw_coordinator::leader::LeaderGate;
use kubeclaw_coordinator::llm::{FakeLlm, StreamEvent};
use kubeclaw_coordinator::singletons::Singletons;
use kubeclaw_coordinator::task::background::{self, BackgroundJobs};
use kubeclaw_coordinator::turn::dead_owner::{LockProbe, NoProbe};
use kubeclaw_coordinator::{run_turn, FakeCapability, FakeJobRunner, TurnDeps};
use kubeclaw_store::task::{self, TaskId, TaskRow, TaskStatus};
use kubeclaw_store::PrincipalId;
use serde_json::json;
use sqlx::PgPool;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

const HANG: Duration = Duration::from_secs(30);

struct W {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    principal: PrincipalId,
    fake: Arc<FakeJobRunner>,
}

async fn world() -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let t = task_world(&pool, json!({"tasks": true}), true).await;
    insert_background_tool(&pool, "slow", 3600, json!({})).await;
    grant_both(&pool, &t.principal, "chan-1", "tool:slow").await;
    W {
        pool,
        _g: g,
        principal: t.principal,
        fake: Arc::new(FakeJobRunner::new(HashMap::new())),
    }
}

struct ScriptedProbe(Result<bool, &'static str>);

#[async_trait]
impl LockProbe for ScriptedProbe {
    async fn takeable(&self, _owner: Uuid) -> anyhow::Result<bool> {
        self.0.map_err(|e| anyhow::anyhow!(e))
    }
}

fn singles(gate: LeaderGate, probe: Arc<dyn LockProbe>) -> Singletons {
    Singletons::new(gate, CoordinatorMode::Active, probe)
}

/// One replica's deps over the shared database and runner.
fn replica(w: &W, me: Uuid, s: Singletons) -> TurnDeps {
    let mut d = rich_deps(
        w.pool.clone(),
        Arc::new(FakeLlm::scripted(vec![])),
        Arc::new(FakeCapability::new(vec![], HashMap::new())),
        Arc::new(RecordingSink::default()),
    );
    d.jobs = w.fake.clone();
    d.background = Arc::new(
        BackgroundJobs::new(BackgroundConfig {
            poll_interval: Duration::from_millis(10),
            ..BackgroundConfig::default()
        })
        .with_instance_id(me)
        .with_singletons(s),
    );
    d
}

fn leader(w: &W, me: Uuid) -> TurnDeps {
    replica(w, me, singles(LeaderGate::always(), Arc::new(NoProbe)))
}

async fn job(w: &W, conv: &str, supervisor: Option<Uuid>) -> TaskRow {
    let row = create_job_row(&w.pool, w.principal, "chan-1", conv, "slow", None).await;
    set_supervisor(&w.pool, row.id, supervisor).await;
    row
}

async fn set_supervisor(pool: &PgPool, id: TaskId, s: Option<Uuid>) {
    sqlx::query("UPDATE task SET supervisor_instance = $2 WHERE id = $1")
        .bind(id.0)
        .bind(s)
        .execute(pool)
        .await
        .unwrap();
}

async fn supervisor_of(pool: &PgPool, id: TaskId) -> Option<Uuid> {
    sqlx::query_scalar("SELECT supervisor_instance FROM task WHERE id = $1")
        .bind(id.0)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn end(pool: &PgPool, id: TaskId) {
    sqlx::query(
        "UPDATE task SET status = 'cancelled', ended_at = now(), cancelled_by = 'system:x', cancel_reason = 'x' WHERE id = $1",
    )
    .bind(id.0)
    .execute(pool)
    .await
    .unwrap();
}

async fn register_alive(pool: &PgPool, id: Uuid) {
    sqlx::query(
        "INSERT INTO coordinator_instance (id, pod_name, pod_ip, gateway_port, admin_port, grpc_port, tls, binary_version, schema_version, mode) \
         VALUES ($1, 'p', '10.0.0.1', 1, 2, 3, false, '0.1.0', 1, 'single')",
    )
    .bind(id)
    .execute(pool)
    .await
    .unwrap();
}

fn finished() -> BgObservation {
    BgObservation::Finished {
        exit_code: 0,
        reason: Some("Completed".into()),
        fed: true,
    }
}

fn script_done(w: &W, row: &TaskRow) {
    w.fake.script_observations(row.id, vec![Ok(finished())]);
    w.fake.script_collect(
        row.id,
        vec![Ok(JobResult::Ok(
            json!({"content": [{"type": "text", "text": "ok"}], "isError": false}),
        ))],
    );
}

#[tokio::test]
async fn a_job_of_a_live_peer_is_neither_adopted_nor_reaped() {
    let w = world().await;
    let (me, peer) = (Uuid::new_v4(), Uuid::new_v4());
    register_alive(&w.pool, peer).await;
    let running = job(&w, "c1", Some(peer)).await;
    let ended = job(&w, "c2", Some(peer)).await;
    end(&w.pool, ended.id).await;
    let d = leader(&w, me);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let r = background::reconcile_until(&d, deadline).await.unwrap();
    assert_eq!((r.adopted, r.completed), (0, 0));
    assert_eq!(
        background::reap_until(&d, deadline).await.unwrap().reaped,
        0
    );
    assert_eq!(w.fake.observed(running.id), 0);
    assert!(w.fake.deleted().is_empty());
    assert_eq!(supervisor_of(&w.pool, running.id).await, Some(peer));
    assert_eq!(supervisor_of(&w.pool, ended.id).await, Some(peer));
}

#[tokio::test]
async fn a_dead_peers_job_is_adopted_once_by_the_leader_and_a_second_claimant_loses() {
    let w = world().await;
    let (a, b, gone) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    register_alive(&w.pool, a).await;
    register_alive(&w.pool, b).await;
    let row = job(&w, "c1", Some(gone)).await;
    script_done(&w, &row);
    let (da, db) = (leader(&w, a), leader(&w, b));
    let (ra, rb) = tokio::join!(background::reconcile(&da), background::reconcile(&db));
    let (ra, rb) = (ra.unwrap(), rb.unwrap());
    assert_eq!(ra.adopted + ra.completed + rb.adopted + rb.completed, 1);
    assert_eq!(w.fake.observed(row.id), 1, "only the winner observed it");
    let won = supervisor_of(&w.pool, row.id).await.unwrap();
    assert!(won == a || won == b);
}

#[tokio::test]
async fn a_peer_that_died_less_than_a_heartbeat_ago_is_adopted_through_the_lock_probe() {
    let w = world().await;
    let (me, peer) = (Uuid::new_v4(), Uuid::new_v4());
    register_alive(&w.pool, peer).await;
    let row = job(&w, "c1", Some(peer)).await;
    script_done(&w, &row);
    let no = replica(&w, me, singles(LeaderGate::always(), Arc::new(NoProbe)));
    assert_eq!(background::reconcile(&no).await.unwrap().completed, 0);
    assert_eq!(supervisor_of(&w.pool, row.id).await, Some(peer));
    let probed = replica(
        &w,
        me,
        singles(LeaderGate::always(), Arc::new(ScriptedProbe(Ok(true)))),
    );
    assert_eq!(background::reconcile(&probed).await.unwrap().completed, 1);
    assert_eq!(supervisor_of(&w.pool, row.id).await, Some(me));
}

/// `n` more running Job rows like `template` (the per-principal running cap would refuse them born cancelled), each older than any
/// row created later, with their own ids.
async fn copies(pool: &PgPool, template: TaskId, n: i64) {
    sqlx::query(
        "INSERT INTO task SELECT (jsonb_populate_record(NULL::task, to_jsonb(t) || jsonb_build_object( \
             'id', c.id, 'external_id', 'job:' || c.id, 'external_key', 'job:' || c.id))).* \
         FROM task t, (SELECT gen_random_uuid() AS id FROM generate_series(1, $2::int)) c WHERE t.id = $1",
    )
    .bind(template.0)
    .bind(n)
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn a_batch_of_live_peer_rows_does_not_hide_a_dead_peers_row_from_reconcile_or_reap() {
    let w = world().await;
    let (me, live, gone) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    register_alive(&w.pool, live).await;
    // A batch-sized run of the live peer's rows, oldest first, then the dead peer's rows behind them.
    let template = job(&w, "peer", Some(live)).await;
    // Created before the copies: the per-principal running cap would refuse them afterwards.
    let orphan = job(&w, "c1", Some(gone)).await;
    let dead_ended = job(&w, "c2", Some(gone)).await;
    end(&w.pool, dead_ended.id).await;
    copies(&w.pool, template.id, background::RECONCILE_BATCH - 1).await;
    script_done(&w, &orphan);
    let d = leader(&w, me);
    let r = background::reconcile(&d).await.unwrap();
    assert_eq!(r.completed, 1, "the dead peer's row is reached: {r:?}");
    assert_eq!(supervisor_of(&w.pool, orphan.id).await, Some(me));
    // The reaper: more than a batch of the live peer's ended rows in front of a dead peer's ended row.
    copies(&w.pool, template.id, background::REAP_BATCH).await;
    sqlx::query("UPDATE task SET status = 'cancelled', ended_at = now() - interval '1 hour', cancelled_by = 'system:x', cancel_reason = 'x' WHERE source = 'job' AND supervisor_instance = $1")
        .bind(live)
        .execute(&w.pool)
        .await
        .unwrap();
    let reaped = background::reap(&d).await.unwrap();
    assert!(
        w.fake.deleted().contains(&dead_ended.id),
        "the dead peer's ended row is reaped behind a batch of live-peer rows: {reaped:?}"
    );
}

#[tokio::test]
async fn a_follower_adopts_and_reaps_nothing_but_handles_its_own_rows() {
    let w = world().await;
    let (me, gone) = (Uuid::new_v4(), Uuid::new_v4());
    let orphan = job(&w, "c1", Some(gone)).await;
    let dead_ended = job(&w, "c2", Some(gone)).await;
    end(&w.pool, dead_ended.id).await;
    let own = job(&w, "c3", Some(me)).await;
    script_done(&w, &own);
    let d = replica(&w, me, singles(LeaderGate::follower(), Arc::new(NoProbe)));
    let r = background::reconcile(&d).await.unwrap();
    assert_eq!(r.completed, 1, "its own row is decided as today");
    assert_eq!(
        background::reap(&d).await.unwrap().reaped,
        1,
        "only its own, now finished, row"
    );
    assert_eq!(w.fake.observed(orphan.id), 0);
    assert_eq!(w.fake.deleted(), vec![own.id]);
    assert_eq!(supervisor_of(&w.pool, orphan.id).await, Some(gone));
    assert_eq!(
        task::get_task(&w.pool, own.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        TaskStatus::Completed
    );
}

#[tokio::test]
async fn a_dead_peers_unreaped_terminal_job_is_deleted_by_the_leader() {
    let w = world().await;
    let (me, gone) = (Uuid::new_v4(), Uuid::new_v4());
    let row = job(&w, "c1", Some(gone)).await;
    end(&w.pool, row.id).await;
    let d = leader(&w, me);
    assert_eq!(background::reap(&d).await.unwrap().reaped, 1);
    assert_eq!(w.fake.deleted(), vec![row.id]);
}

#[tokio::test]
async fn a_probe_or_database_error_adopts_nothing_and_still_handles_own_rows() {
    let w = world().await;
    let (me, peer) = (Uuid::new_v4(), Uuid::new_v4());
    register_alive(&w.pool, peer).await;
    let orphan = job(&w, "c1", Some(peer)).await;
    let ended = job(&w, "c2", Some(peer)).await;
    end(&w.pool, ended.id).await;
    let own = job(&w, "c3", Some(me)).await;
    script_done(&w, &own);
    let d = replica(
        &w,
        me,
        singles(LeaderGate::always(), Arc::new(ScriptedProbe(Err("boom")))),
    );
    let r = background::reconcile(&d).await.unwrap();
    assert_eq!(r.completed, 1);
    assert_eq!(
        background::reap(&d).await.unwrap().reaped,
        1,
        "only its own, now finished, row"
    );
    assert_eq!(w.fake.observed(orphan.id), 0);
    assert_eq!(w.fake.deleted(), vec![own.id]);
    assert_eq!(supervisor_of(&w.pool, orphan.id).await, Some(peer));
    assert_eq!(supervisor_of(&w.pool, ended.id).await, Some(peer));
}

#[tokio::test]
async fn a_null_supervisor_row_is_adoptable() {
    let w = world().await;
    let me = Uuid::new_v4();
    let row = job(&w, "c1", None).await;
    script_done(&w, &row);
    let d = leader(&w, me);
    assert_eq!(background::reconcile(&d).await.unwrap().completed, 1);
    assert_eq!(supervisor_of(&w.pool, row.id).await, Some(me));
}

#[tokio::test]
async fn a_started_job_names_its_starter_as_supervisor() {
    let w = world().await;
    let me = Uuid::new_v4();
    let calls = vec![
        StreamEvent::ToolCall {
            id: "c-bg".into(),
            name: "slow".into(),
            arguments: json!({}),
        },
        StreamEvent::End {
            stop_reason: "tool_use".into(),
        },
    ];
    let llm = Arc::new(FakeLlm::scripted(vec![calls, done()]));
    let mut d = leader(&w, me);
    d.llm = llm;
    let ctx = turn_ctx(&w.pool, w.principal, "chan-1", "c1").await;
    tokio::time::timeout(HANG, run_turn(&d, ctx, Some("go".into()), Vec::new()))
        .await
        .expect("run_turn")
        .expect("run_turn");
    let ids: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM task WHERE source = 'job'")
        .fetch_all(&w.pool)
        .await
        .unwrap();
    assert_eq!(ids.len(), 1);
    assert_eq!(
        supervisor_of(&w.pool, TaskId(ids[0])).await,
        Some(d.background.instance_id())
    );
    assert_eq!(d.background.instance_id(), me);
}
