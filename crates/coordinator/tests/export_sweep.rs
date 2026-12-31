//! The leader's export sweep (docs/specs/2026-12-30-v2-run-file-export.md 8.9) over real Postgres and the in-memory bucket.
//!
//! The export gauges and the sweep counters are process-global: every test takes `SERIAL` for its whole body.
mod common;

use common::{create_task_row, insert_channel, insert_user, test_deps};
use kubeclaw_coordinator::config::{BackgroundConfig, CoordinatorMode};
use kubeclaw_coordinator::export::memory::MemoryStore;
use kubeclaw_coordinator::export::{object_key, ExportConfig, Exports};
use kubeclaw_coordinator::leader::LeaderGate;
use kubeclaw_coordinator::singletons::Singletons;
use kubeclaw_coordinator::task::background::BackgroundJobs;
use kubeclaw_coordinator::task::export_sweep::{self, ExportSweepReport};
use kubeclaw_coordinator::turn::control::TurnControl;
use kubeclaw_coordinator::turn::dead_owner::NoProbe;
use kubeclaw_coordinator::turn::TurnDeps;
use kubeclaw_store::conversation::load_or_create_conversation;
use kubeclaw_store::run_export::{self, Anchor, ExportCaps, NewExport, Reserved};
use sqlx::PgPool;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const PREFIX: &str = "pre";
const RETAIN: Duration = Duration::from_secs(3600);

struct W {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    mem: Arc<MemoryStore>,
    exports: Arc<Exports>,
    alice: Uuid,
    conv: Uuid,
    deps: Arc<TurnDeps>,
}

fn config() -> ExportConfig {
    ExportConfig {
        endpoint: "http://garage:3900".into(),
        region: "garage".into(),
        bucket: "exports".into(),
        prefix: PREFIX.into(),
        access_key_id: "key".into(),
        secret_access_key: "secret".into(),
        file_max_bytes: 1 << 30,
        task_max_bytes: 1 << 30,
        principal_max_bytes: 0,
        total_max_bytes: 0,
        retain: RETAIN,
    }
}

fn deps_with(pool: &PgPool, exports: &Arc<Exports>, gate: LeaderGate) -> Arc<TurnDeps> {
    let mut d = test_deps(pool.clone());
    d.turn_control = Arc::new(TurnControl::default().with_exports(Some(exports.clone())));
    d.background = Arc::new(
        BackgroundJobs::new(BackgroundConfig::default())
            .with_instance_id(Uuid::new_v4())
            .with_singletons(Singletons::new(
                gate,
                CoordinatorMode::Active,
                Arc::new(NoProbe),
            )),
    );
    Arc::new(d)
}

async fn world() -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "chan-1").await;
    let alice = insert_user(&pool, "alice").await;
    common::seed_capability_with_uses(
        &pool,
        "echo",
        "http://echo.test/mcp",
        serde_json::json!({"tasks": true, "exports": true}),
    )
    .await;
    let conv = load_or_create_conversation(&pool, "chan-1", "c1")
        .await
        .unwrap()
        .0;
    let mem = Arc::new(MemoryStore::new());
    let exports = Exports::new(config(), mem.clone());
    let deps = deps_with(&pool, &exports, LeaderGate::always());
    W {
        pool,
        _g: g,
        mem,
        exports,
        alice: alice.0,
        conv,
        deps,
    }
}

/// Reserves a row for `anchor` with its object in the bucket; `commit` makes it `ready`.
async fn seed(w: &W, anchor: &Anchor, name: &str, commit: bool) -> (Uuid, String) {
    let id = Uuid::new_v4();
    let key = object_key(PREFIX, anchor, id);
    let r = run_export::reserve(
        &w.pool,
        &NewExport {
            id,
            anchor,
            principal: w.alice,
            conversation_id: None,
            run_id: None,
            sandbox: "box",
            path: name,
            size: 4,
            object_key: &key,
        },
        ExportCaps {
            anchor_bytes: 1 << 40,
            principal_bytes: 0,
            total_bytes: 0,
        },
    )
    .await
    .unwrap();
    assert!(matches!(r, Reserved::Ok { .. }), "{r:?}");
    use kubeclaw_coordinator::export::ExportStore;
    w.mem
        .put(&key, bytes::Bytes::from_static(b"data"))
        .await
        .unwrap();
    if commit {
        assert!(run_export::commit(&w.pool, id, &[7u8; 32]).await.unwrap());
    }
    (id, key)
}

async fn age(w: &W, id: Uuid, secs: i64) {
    sqlx::query("UPDATE run_export SET created_at = now() - make_interval(secs => $2), committed_at = CASE WHEN committed_at IS NULL THEN NULL ELSE now() - make_interval(secs => $2) END WHERE id = $1")
        .bind(id)
        .bind(secs as f64)
        .execute(&w.pool)
        .await
        .unwrap();
}

async fn state(w: &W, id: Uuid) -> Option<String> {
    sqlx::query_scalar("SELECT state FROM run_export WHERE id = $1")
        .bind(id)
        .fetch_optional(&w.pool)
        .await
        .unwrap()
}

async fn rows(w: &W) -> i64 {
    run_export::row_count(&w.pool).await.unwrap()
}

async fn new_run(w: &W) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO agent_run (id, profile, mode, principal, conversation_id, channel_instance_id, conversation_ref, parent_turn_id, \
                                parent_tool_use_id, status, profile_snapshot, effective_tools, task_text, started_by) \
         VALUES ($1, 'general', 'foreground', $2, $3, 'chan-1', 'c1', 'p1', 'u', 'running', '{}', '[]', '', 'model')",
    )
    .bind(id)
    .bind(w.alice)
    .bind(w.conv)
    .execute(&w.pool)
    .await
    .unwrap();
    id
}

fn metric(name: &str) -> f64 {
    let mut out = String::new();
    kubeclaw_coordinator::export::metrics::render(&mut out);
    out.lines()
        .find_map(|l| l.strip_prefix(name))
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0.0)
}

#[tokio::test]
async fn expired_rows_by_task_end_run_end_and_turn_commit_leave_the_store() {
    let _s = SERIAL.lock().await;
    let w = world().await;
    let task = create_task_row(
        &w.pool,
        kubeclaw_store::PrincipalId(w.alice),
        "chan-1",
        "c1",
        "echo",
        "t1",
        None,
    )
    .await
    .id
    .0;
    let run = new_run(&w).await;
    let (by_task, k1) = seed(&w, &Anchor::Task(task), "a", true).await;
    let (by_run, k2) = seed(&w, &Anchor::Run(run), "b", true).await;
    let (by_turn, k3) = seed(&w, &Anchor::Turn("turn-1".into()), "c", true).await;
    let (young, k4) = seed(&w, &Anchor::Turn("turn-2".into()), "d", true).await;
    // The task and the run ended past the retention; the turn committed past it; the fourth is young.
    let ago = RETAIN.as_secs() as f64 + 60.0;
    sqlx::query("UPDATE task SET status = 'cancelled', cancelled_by = 'system:test', ended_at = now() - make_interval(secs => $2) WHERE id = $1")
        .bind(task).bind(ago).execute(&w.pool).await.unwrap();
    sqlx::query("UPDATE agent_run SET status = 'completed', ended_at = now() - make_interval(secs => $2) WHERE id = $1")
        .bind(run).bind(ago).execute(&w.pool).await.unwrap();
    age(&w, by_turn, ago as i64).await;
    let report = export_sweep::sweep_once(&w.deps).await.unwrap();
    assert_eq!(report.expired, 3, "{report:?}");
    // The expire step marks and the same pass deletes (the bucket is up).
    assert_eq!(report.deleted, 3, "{report:?}");
    assert_eq!(report.failures, 0);
    for id in [by_task, by_run, by_turn] {
        assert_eq!(state(&w, id).await, None);
    }
    let left: Vec<String> = w.mem.objects().into_keys().collect();
    assert_eq!(left, vec![k4.clone()], "only the young object stays");
    assert_eq!(state(&w, young).await.as_deref(), Some("ready"));
    let _ = (k1, k2, k3);
}

#[tokio::test]
async fn a_stale_upload_is_aborted_and_its_row_deleted() {
    let _s = SERIAL.lock().await;
    let w = world().await;
    use kubeclaw_coordinator::export::ExportStore;
    // A multipart upload with a recorded upload id.
    let (multi, key_m) = seed(&w, &Anchor::Turn("t".into()), "m", false).await;
    w.mem.delete(&key_m).await.unwrap();
    let upload = w.mem.create_multipart(&key_m).await.unwrap();
    assert!(run_export::set_upload_id(&w.pool, multi, &upload)
        .await
        .unwrap());
    // A single put the server applied: no upload id, the object exists.
    let (single, key_s) = seed(&w, &Anchor::Turn("t".into()), "s", false).await;
    // A row whose commit was lost after the upload completed: upload id set, object exists.
    let (lost, key_l) = seed(&w, &Anchor::Turn("t".into()), "l", false).await;
    let up2 = w.mem.create_multipart(&key_l).await.unwrap();
    let tag = w
        .mem
        .upload_part(&key_l, &up2, 1, bytes::Bytes::from_static(b"data"))
        .await
        .unwrap();
    w.mem
        .complete_multipart(&key_l, &up2, vec![tag])
        .await
        .unwrap();
    assert!(run_export::set_upload_id(&w.pool, lost, &up2)
        .await
        .unwrap());
    for id in [multi, single, lost] {
        age(&w, id, 16 * 60).await;
    }
    assert_eq!(w.mem.open_uploads(), 1);
    let before = metric("kubeclaw_export_sweep_deleted_total{reason=\"reclaimed\"} ");
    let report = export_sweep::sweep_once(&w.deps).await.unwrap();
    assert_eq!(report.reclaimed, 3, "{report:?}");
    assert_eq!(
        rows(&w).await,
        0,
        "every row is gone, so its caps are released"
    );
    assert_eq!(w.mem.open_uploads(), 0, "the upload was aborted");
    assert!(w.mem.objects().is_empty(), "{:?}", w.mem.objects().keys());
    assert_eq!(
        metric("kubeclaw_export_sweep_deleted_total{reason=\"reclaimed\"} ") - before,
        3.0
    );
    let _ = key_s;
}

#[tokio::test]
async fn a_young_upload_is_kept() {
    let _s = SERIAL.lock().await;
    let w = world().await;
    let (id, key) = seed(&w, &Anchor::Turn("t".into()), "y", false).await;
    age(&w, id, 14 * 60).await;
    let report = export_sweep::sweep_once(&w.deps).await.unwrap();
    assert_eq!(report, ExportSweepReport::default());
    assert_eq!(state(&w, id).await.as_deref(), Some("uploading"));
    assert!(w.mem.objects().contains_key(&key));
}

#[tokio::test]
async fn a_failed_delete_keeps_the_row_and_counts() {
    let _s = SERIAL.lock().await;
    let w = world().await;
    use kubeclaw_coordinator::export::ExportStore;
    let (erasing, k1) = seed(&w, &Anchor::Turn("t".into()), "e", true).await;
    assert!(run_export::mark_erasing(&w.pool, erasing).await.unwrap());
    let (stale, k2) = seed(&w, &Anchor::Turn("t".into()), "s", false).await;
    age(&w, stale, 20 * 60).await;
    let fails = metric("kubeclaw_export_sweep_failures_total ");
    w.mem.fail_next("delete");
    let r1 = export_sweep::sweep_once(&w.deps).await.unwrap();
    assert_eq!(r1.failures, 1, "{r1:?}");
    // The stale row (reclaimed first) took the failure, so its row and object stay; the erasing row went.
    assert_eq!(state(&w, stale).await.as_deref(), Some("uploading"));
    assert!(w.mem.objects().contains_key(&k2));
    assert_eq!(state(&w, erasing).await, None);
    assert!(!w.mem.objects().contains_key(&k1));
    assert!(metric("kubeclaw_export_sweep_failures_total ") > fails);
    // A failed abort keeps the row as well.
    let (multi, km) = seed(&w, &Anchor::Turn("t".into()), "m", false).await;
    let up = w.mem.create_multipart(&km).await.unwrap();
    run_export::set_upload_id(&w.pool, multi, &up)
        .await
        .unwrap();
    assert!(run_export::mark_erasing(&w.pool, multi).await.unwrap());
    w.mem.fail_next("abort");
    let r2 = export_sweep::sweep_once(&w.deps).await.unwrap();
    assert!(r2.failures >= 1, "{r2:?}");
    assert_eq!(state(&w, multi).await.as_deref(), Some("erasing"));
    // Once the backoff lapses, the next pass finishes everything.
    sqlx::query("UPDATE run_export SET sweep_after = now() - interval '1 second'")
        .execute(&w.pool)
        .await
        .unwrap();
    let r3 = export_sweep::sweep_once(&w.deps).await.unwrap();
    assert_eq!(r3.failures, 0, "{r3:?}");
    assert_eq!(rows(&w).await, 0);
    assert!(w.mem.objects().is_empty());
    assert_eq!(w.mem.open_uploads(), 0);
}

#[tokio::test]
async fn an_unavailable_store_only_expires() {
    let _s = SERIAL.lock().await;
    let w = world().await;
    let (old, key) = seed(&w, &Anchor::Turn("t".into()), "o", true).await;
    age(&w, old, RETAIN.as_secs() as i64 + 60).await;
    let (erasing, _) = seed(&w, &Anchor::Turn("t".into()), "e", true).await;
    run_export::mark_erasing(&w.pool, erasing).await.unwrap();
    let (stale, _) = seed(&w, &Anchor::Turn("t".into()), "s", false).await;
    age(&w, stale, 20 * 60).await;
    w.exports.set_available(false);
    let before = w.mem.calls().len();
    let report = export_sweep::sweep_once(&w.deps).await.unwrap();
    assert_eq!(
        report,
        ExportSweepReport {
            expired: 1,
            ..Default::default()
        }
    );
    assert_eq!(
        w.mem.calls().len(),
        before,
        "no bucket call while it is down"
    );
    assert_eq!(state(&w, old).await.as_deref(), Some("erasing"));
    assert_eq!(rows(&w).await, 3);
    assert!(w.mem.objects().contains_key(&key));
    // Back up: the next pass finishes the three.
    w.exports.set_available(true);
    let r = export_sweep::sweep_once(&w.deps).await.unwrap();
    assert_eq!((r.deleted, r.reclaimed), (2, 1), "{r:?}");
    assert_eq!(rows(&w).await, 0);
}

#[tokio::test]
async fn only_the_leader_sweeps() {
    let _s = SERIAL.lock().await;
    let w = world().await;
    let (id, key) = seed(&w, &Anchor::Turn("t".into()), "e", true).await;
    run_export::mark_erasing(&w.pool, id).await.unwrap();
    let hour = Duration::from_secs(3600);
    let follower = deps_with(&w.pool, &w.exports, LeaderGate::follower());
    export_sweep::tick(&follower).await;
    assert!(
        follower.background.export_sweep_due(hour),
        "the follower did not consume the timer"
    );
    assert_eq!(
        export_sweep::sweep_once(&follower).await.unwrap(),
        ExportSweepReport::default()
    );
    assert_eq!(state(&w, id).await.as_deref(), Some("erasing"));
    assert!(w.mem.objects().contains_key(&key));
    export_sweep::tick(&w.deps).await;
    assert!(
        !w.deps.background.export_sweep_due(hour),
        "the leader's tick consumed the timer"
    );
    let end = tokio::time::Instant::now() + Duration::from_secs(20);
    while state(&w, id).await.is_some() && tokio::time::Instant::now() < end {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(state(&w, id).await, None, "the leader's tick swept");
    assert!(w.mem.objects().is_empty());
}

#[tokio::test]
async fn gauges_follow_the_rows() {
    let _s = SERIAL.lock().await;
    let w = world().await;
    seed(&w, &Anchor::Turn("a".into()), "a", true).await;
    seed(&w, &Anchor::Turn("b".into()), "b", true).await;
    seed(&w, &Anchor::Turn("c".into()), "c", false).await;
    export_sweep::sweep_once(&w.deps).await.unwrap();
    assert_eq!(metric("kubeclaw_export_objects "), 3.0);
    assert_eq!(metric("kubeclaw_export_stored_bytes "), 12.0);
    let (gone, _) = seed(&w, &Anchor::Turn("d".into()), "d", true).await;
    run_export::mark_erasing(&w.pool, gone).await.unwrap();
    export_sweep::sweep_once(&w.deps).await.unwrap();
    assert_eq!(metric("kubeclaw_export_objects "), 3.0);
    // Down: the gauges still follow the database.
    w.exports.set_available(false);
    let (e, _) = seed(&w, &Anchor::Turn("e".into()), "e", true).await;
    export_sweep::sweep_once(&w.deps).await.unwrap();
    assert_eq!(metric("kubeclaw_export_objects "), 4.0);
    let _ = e;
}

/// Seeds `n` erasing rows whose delete the bucket always refuses, oldest first.
async fn refused_rows(w: &W, n: usize) -> Vec<Uuid> {
    let mut ids = vec![];
    for i in 0..n {
        let (id, key) = seed(w, &Anchor::Turn(format!("bad-{i}")), "b", true).await;
        run_export::mark_erasing(&w.pool, id).await.unwrap();
        age(w, id, 3600 + 100 * (n - i) as i64).await;
        w.mem.refuse_key(&key);
        ids.push(id);
    }
    ids
}

#[tokio::test]
async fn refused_rows_never_hold_up_a_newer_erasure() {
    let _s = SERIAL.lock().await;
    let w = world().await;
    let bad = refused_rows(&w, 6).await;
    let (newer, key) = seed(&w, &Anchor::Turn("new".into()), "n", true).await;
    run_export::mark_erasing(&w.pool, newer).await.unwrap();
    let r1 = export_sweep::sweep_once(&w.deps).await.unwrap();
    assert_eq!(r1.failures, 6, "{r1:?}");
    assert_eq!(
        r1.deleted, 1,
        "the newer row went in the first pass: {r1:?}"
    );
    assert_eq!(state(&w, newer).await, None);
    assert!(!w.mem.objects().contains_key(&key));
    for id in &bad {
        assert_eq!(state(&w, *id).await.as_deref(), Some("erasing"));
    }
    assert_eq!(metric("kubeclaw_export_sweep_backed_off "), 6.0);
    // Backed off: the next pass does not touch them (no bucket call), and the gauges still count their objects.
    let before = w.mem.calls().len();
    let r2 = export_sweep::sweep_once(&w.deps).await.unwrap();
    assert_eq!(r2, ExportSweepReport::default());
    assert_eq!(w.mem.calls().len(), before);
    assert_eq!(metric("kubeclaw_export_objects "), 6.0);
    // Once the backoff lapses they are tried again, and a lifted refusal lets them go.
    sqlx::query("UPDATE run_export SET sweep_after = now() - interval '1 second'")
        .execute(&w.pool)
        .await
        .unwrap();
    let r3 = export_sweep::sweep_once(&w.deps).await.unwrap();
    assert_eq!(r3.failures, 6, "{r3:?}");
    let attempts: i32 = sqlx::query_scalar("SELECT min(sweep_attempts) FROM run_export")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(attempts, 2);
}

#[tokio::test]
async fn a_row_that_runs_out_of_time_is_backed_off_and_holds_up_no_other_row() {
    let _s = SERIAL.lock().await;
    let w = world().await;
    let (slow, slow_key) = seed(&w, &Anchor::Turn("slow".into()), "s", true).await;
    run_export::mark_erasing(&w.pool, slow).await.unwrap();
    age(&w, slow, 3600).await;
    w.mem.stall_key(&slow_key);
    let (newer, key) = seed(&w, &Anchor::Turn("new".into()), "n", true).await;
    run_export::mark_erasing(&w.pool, newer).await.unwrap();
    // The slow row goes first (oldest) and takes its whole row budget; the newer one still goes in the same pass.
    let r = export_sweep::sweep_once(&w.deps).await.unwrap();
    assert_eq!((r.deleted, r.failures), (1, 1), "{r:?}");
    assert_eq!(state(&w, newer).await, None);
    assert!(!w.mem.objects().contains_key(&key));
    let (after, attempts): (Option<chrono::DateTime<chrono::Utc>>, i32) =
        sqlx::query_as("SELECT sweep_after, sweep_attempts FROM run_export WHERE id = $1")
            .bind(slow)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert!(
        after.is_some() && attempts == 1,
        "the slow row is backed off"
    );
    // The next pass leaves it alone: no bucket call, no row budget spent.
    let before = w.mem.calls().len();
    let started = std::time::Instant::now();
    let r = export_sweep::sweep_once(&w.deps).await.unwrap();
    assert_eq!(r, ExportSweepReport::default());
    assert_eq!(w.mem.calls().len(), before);
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
}

#[tokio::test]
async fn a_transport_outage_gives_up_early_and_costs_no_backoff() {
    let _s = SERIAL.lock().await;
    let w = world().await;
    for i in 0..8 {
        let (id, _) = seed(&w, &Anchor::Turn(format!("t{i}")), "x", true).await;
        run_export::mark_erasing(&w.pool, id).await.unwrap();
    }
    w.mem.set_unreachable(true);
    let before = w.mem.calls().len();
    let r = export_sweep::sweep_once(&w.deps).await.unwrap();
    assert_eq!(r.deleted, 0);
    assert_eq!(r.failures, 5, "the pass gave up after five: {r:?}");
    assert_eq!(w.mem.calls().len() - before, 5);
    assert_eq!(rows(&w).await, 8);
    let backed: i64 =
        sqlx::query_scalar("SELECT count(*) FROM run_export WHERE sweep_after IS NOT NULL")
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(backed, 0, "an outage says nothing about the rows");
    w.mem.set_unreachable(false);
    let r = export_sweep::sweep_once(&w.deps).await.unwrap();
    assert_eq!(r.deleted, 8, "{r:?}");
}

#[tokio::test]
async fn deleted_objects_are_counted_by_why_they_went() {
    let _s = SERIAL.lock().await;
    let w = world().await;
    let get = |r: &str| {
        metric(&format!(
            "kubeclaw_export_sweep_deleted_total{{reason=\"{r}\"}} "
        ))
    };
    let (e0, x0, c0) = (get("erased"), get("expired"), get("reclaimed"));
    let (erased, _) = seed(&w, &Anchor::Turn("a".into()), "a", true).await;
    run_export::mark_erasing(&w.pool, erased).await.unwrap();
    let (old, _) = seed(&w, &Anchor::Turn("b".into()), "b", true).await;
    age(&w, old, RETAIN.as_secs() as i64 + 60).await;
    let (stale, _) = seed(&w, &Anchor::Turn("c".into()), "c", false).await;
    age(&w, stale, 20 * 60).await;
    export_sweep::sweep_once(&w.deps).await.unwrap();
    assert_eq!(
        (
            get("erased") - e0,
            get("expired") - x0,
            get("reclaimed") - c0
        ),
        (1.0, 1.0, 1.0)
    );
}

#[tokio::test]
async fn a_failed_pass_counts_once_and_a_demoted_replica_zeroes_its_gauges() {
    let _s = SERIAL.lock().await;
    let w = world().await;
    let (id, _) = seed(&w, &Anchor::Turn("a".into()), "a", true).await;
    run_export::mark_erasing(&w.pool, id).await.unwrap();
    export_sweep::sweep_once(&w.deps).await.unwrap();
    let (gone, _) = seed(&w, &Anchor::Turn("b".into()), "b", true).await;
    run_export::mark_erasing(&w.pool, gone).await.unwrap();
    let before = metric("kubeclaw_export_sweep_failures_total ");
    w.mem.fail_next("delete");
    export_sweep::sweep_once(&w.deps).await.unwrap();
    assert_eq!(
        metric("kubeclaw_export_sweep_failures_total ") - before,
        1.0
    );
    assert_eq!(metric("kubeclaw_export_objects "), 1.0);
    let follower = deps_with(&w.pool, &w.exports, LeaderGate::follower());
    export_sweep::tick(&follower).await;
    assert_eq!(metric("kubeclaw_export_objects "), 0.0);
    assert_eq!(metric("kubeclaw_export_stored_bytes "), 0.0);
}
