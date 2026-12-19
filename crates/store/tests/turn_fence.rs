//! The turn fence (docs/specs/2026-12-11-v2-coordinator-ha.md section 8 item 13, HA-D2): every turn-row writer refuses a stale
//! owner or execution, a missing row passes, and `fence` serialises against `take_over`'s row lock in both directions.

use kubeclaw_store::fence::{fence, is_fenced, Fence, FenceError};
use kubeclaw_store::turn::*;
use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
use serde_json::json;
use sqlx::PgPool;
use std::time::Duration;
use uuid::Uuid;

const LEASE: Duration = Duration::from_secs(60);
const A: Uuid = Uuid::from_u128(1);
const B: Uuid = Uuid::from_u128(2);

struct World {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    user: Uuid,
}

async fn world() -> World {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "c1", "none").await;
    let user = insert_user(&pool, "alice", None, "active").await;
    World { pool, _g: g, user }
}

fn new_turn(w: &World) -> NewTurn {
    let id = Uuid::new_v4();
    NewTurn {
        id,
        kind: TurnKind::Inbound,
        channel_instance_id: "c1".into(),
        // One running row per conversation key (migration 0114).
        conversation_ref: format!("room-{id}"),
        principal_id: w.user,
        conversation_id: None,
        source_ref: None,
        payload: Some(json!({"text": "hello"})),
        owner: A,
        lease: LEASE,
        resume: None,
        admitted_by: None,
        owner_subject: None,
    }
}

/// A row owned by A at execution 0: `queued` (admitted with `key`) or `running`.
async fn row(w: &World, key: &str, running: bool) -> Uuid {
    let t = new_turn(w);
    let mut tx = w.pool.begin().await.unwrap();
    admit_inbound_turn(&mut tx, "c1", Some(key), &t, running)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    t.id
}

async fn snapshot(w: &World, id: Uuid) -> String {
    sqlx::query_scalar("SELECT row_to_json(t)::text FROM turn t WHERE id = $1")
        .bind(id)
        .fetch_one(&w.pool)
        .await
        .unwrap()
}

fn patch() -> ResumePatch {
    ResumePatch {
        phase: Some(ResumePhase::PreInput),
        ..Default::default()
    }
}

fn fenced<T: std::fmt::Debug>(r: Result<T, FenceError>) -> bool {
    matches!(r, Err(FenceError::Fenced))
}

#[derive(Clone, Copy, Debug)]
enum Take {
    Plain,
    Resume,
}

async fn take(w: &World, id: Uuid, how: Take) {
    let queued = get(&w.pool, id).await.unwrap().unwrap().state == TurnState::Queued;
    let ok = match how {
        Take::Plain => take_over(&w.pool, id, B, LEASE).await.unwrap(),
        // A resume takeover needs a running row; a queued row is always taken over plainly.
        Take::Resume if queued => take_over(&w.pool, id, B, LEASE).await.unwrap(),
        Take::Resume => take_over_for_resume(&w.pool, id, B, LEASE, 5)
            .await
            .unwrap(),
    };
    assert!(ok);
}

#[tokio::test]
async fn every_guarded_turn_write_returns_fenced_after_a_takeover() {
    for how in [Take::Plain, Take::Resume] {
        let w = world().await;
        let old = Fence::fresh;
        // Each write gets its own row, so one write's effect cannot mask the next.
        let q = row(&w, "kq", false).await;
        let r = row(&w, "kr", true).await;
        let ids = [q, r];
        for id in ids {
            take(&w, id, how).await;
        }
        let before: Vec<String> = [snapshot(&w, q).await, snapshot(&w, r).await].into();
        let conv = Uuid::new_v4();

        assert!(fenced(mark_running(&w.pool, &old(q, A), LEASE).await));
        assert!(fenced(end(&w.pool, &old(r, A), EndReason::Completed).await));
        assert!(fenced(release(&w.pool, &old(r, A)).await));
        let mut tx = w.pool.begin().await.unwrap();
        assert!(fenced(
            release_inbound_turn(&mut tx, "c1", "kr", &old(r, A)).await
        ));
        tx.rollback().await.unwrap();
        assert!(fenced(set_end_routed(&w.pool, &old(r, A)).await));
        assert!(fenced(set_conversation_id(&w.pool, &old(r, A), conv).await));
        assert!(fenced(merge_resume(&w.pool, &old(r, A), &patch()).await));
        assert!(fenced(null_payload(&w.pool, &old(r, A)).await));

        let after = [snapshot(&w, q).await, snapshot(&w, r).await];
        assert_eq!(before, after, "{how:?}: a fenced write changed the row");
    }
}

#[tokio::test]
async fn the_new_owner_at_the_new_execution_passes() {
    for how in [Take::Plain, Take::Resume] {
        let w = world().await;
        let f = |id| Fence {
            turn: id,
            owner: B,
            execution: 1,
        };
        let q = row(&w, "kq", false).await;
        take(&w, q, how).await;
        assert!(mark_running(&w.pool, &f(q), LEASE).await.unwrap());
        assert_eq!(get(&w.pool, q).await.unwrap().unwrap().owner_instance, B);

        let r = row(&w, "kr", true).await;
        take(&w, r, how).await;
        let conv = kubeclaw_store::conversation::load_or_create_conversation(&w.pool, "c1", "room")
            .await
            .unwrap()
            .0;
        assert!(set_end_routed(&w.pool, &f(r)).await.unwrap());
        assert!(set_conversation_id(&w.pool, &f(r), conv).await.unwrap());
        assert!(merge_resume(&w.pool, &f(r), &patch()).await.unwrap());
        assert!(null_payload(&w.pool, &f(r)).await.unwrap());
        assert!(end(&w.pool, &f(r), EndReason::Completed).await.unwrap());

        let s = row(&w, "ks", true).await;
        take(&w, s, how).await;
        assert!(release(&w.pool, &f(s)).await.unwrap());

        let t = row(&w, "kt", true).await;
        take(&w, t, how).await;
        let mut tx = w.pool.begin().await.unwrap();
        assert!(release_inbound_turn(&mut tx, "c1", "kt", &f(t))
            .await
            .unwrap());
        tx.commit().await.unwrap();
    }
}

#[tokio::test]
async fn an_absent_row_is_not_fenced() {
    let w = world().await;
    let f = Fence::fresh(Uuid::new_v4(), A);
    assert!(!mark_running(&w.pool, &f, LEASE).await.unwrap());
    assert!(!end(&w.pool, &f, EndReason::Completed).await.unwrap());
    assert!(!release(&w.pool, &f).await.unwrap());
    let mut tx = w.pool.begin().await.unwrap();
    assert!(!release_inbound_turn(&mut tx, "c1", "nokey", &f)
        .await
        .unwrap());
    tx.commit().await.unwrap();
    assert!(!set_end_routed(&w.pool, &f).await.unwrap());
    assert!(!set_conversation_id(&w.pool, &f, Uuid::new_v4())
        .await
        .unwrap());
    assert!(!merge_resume(&w.pool, &f, &patch()).await.unwrap());
    assert!(!null_payload(&w.pool, &f).await.unwrap());
    let mut c = w.pool.acquire().await.unwrap();
    fence(&mut c, &f).await.unwrap();
}

#[tokio::test]
async fn end_reports_false_not_fenced_when_our_own_row_is_already_ended() {
    let w = world().await;
    let id = row(&w, "k1", true).await;
    let f = Fence::fresh(id, A);
    assert!(end(&w.pool, &f, EndReason::Completed).await.unwrap());
    assert!(!end(&w.pool, &f, EndReason::Failed).await.unwrap());
}

#[tokio::test]
async fn end_if_owned_ends_only_a_row_the_owner_still_holds() {
    let w = world().await;
    let mine = row(&w, "k1", true).await;
    let taken = row(&w, "k2", true).await;
    assert!(end_if_owned(&w.pool, mine, A, EndReason::Failed)
        .await
        .unwrap());
    assert!(!end_if_owned(&w.pool, mine, A, EndReason::Failed)
        .await
        .unwrap());
    take(&w, taken, Take::Plain).await;
    assert!(fenced(
        end_if_owned(&w.pool, taken, A, EndReason::Failed).await
    ));
    assert_eq!(
        get(&w.pool, taken).await.unwrap().unwrap().state,
        TurnState::Running
    );
    assert!(!end_if_owned(&w.pool, Uuid::new_v4(), A, EndReason::Failed)
        .await
        .unwrap());
}

#[tokio::test]
async fn fence_waits_behind_a_taker_and_then_reports_fenced() {
    let w = world().await;
    let id = row(&w, "k1", true).await;
    let mut tx1 = w.pool.begin().await.unwrap();
    assert!(take_over(&mut *tx1, id, B, LEASE).await.unwrap());
    let pool = w.pool.clone();
    let h = tokio::spawn(async move {
        let mut tx2 = pool.begin().await.unwrap();
        fence(&mut tx2, &Fence::fresh(id, A)).await
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!h.is_finished(), "the fence did not wait for the taker");
    tx1.commit().await.unwrap();
    assert!(fenced(h.await.unwrap()));
}

#[tokio::test]
async fn a_fence_holder_blocks_a_taker_until_it_commits() {
    let w = world().await;
    let id = row(&w, "k1", true).await;
    let mut tx1 = w.pool.begin().await.unwrap();
    fence(&mut tx1, &Fence::fresh(id, A)).await.unwrap();
    let pool = w.pool.clone();
    let h = tokio::spawn(async move { take_over(&pool, id, B, LEASE).await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!h.is_finished(), "the taker did not wait for the fence");
    tx1.commit().await.unwrap();
    assert!(h.await.unwrap().unwrap());
}

#[tokio::test]
async fn a_fence_that_waits_past_the_statement_timeout_is_fenced() {
    let w = world().await;
    let id = row(&w, "k1", true).await;
    let mut tx1 = w.pool.begin().await.unwrap();
    assert!(take_over(&mut *tx1, id, B, LEASE).await.unwrap());
    let mut tx2 = w.pool.begin().await.unwrap();
    sqlx::query("SET LOCAL statement_timeout = '200ms'")
        .execute(&mut *tx2)
        .await
        .unwrap();
    let err = fence(&mut tx2, &Fence::fresh(id, A)).await.unwrap_err();
    assert!(matches!(err, FenceError::TimedOut(_)), "{err:?}");
    let any: anyhow::Error = err.into();
    assert!(is_fenced(&any.context("while writing")));
    tx1.rollback().await.unwrap();
}

#[tokio::test]
async fn renew_leases_returns_the_renewed_ids_and_executions_and_skips_taken_over_rows() {
    let w = world().await;
    let a = row(&w, "k1", true).await;
    let b = row(&w, "k2", true).await;
    let done = row(&w, "k3", true).await;
    sqlx::query("UPDATE turn SET execution = 2 WHERE id = $1")
        .bind(b)
        .execute(&w.pool)
        .await
        .unwrap();
    assert!(end(&w.pool, &Fence::fresh(done, A), EndReason::Completed)
        .await
        .unwrap());
    let mut got = renew_leases(&w.pool, A, LEASE).await.unwrap();
    got.sort();
    let mut want = vec![(a, 0), (b, 2)];
    want.sort();
    assert_eq!(got, want);

    sqlx::query("UPDATE turn SET lease_until = now() - interval '1 hour' WHERE id = $1")
        .bind(a)
        .execute(&w.pool)
        .await
        .unwrap();
    take(&w, a, Take::Plain).await;
    sqlx::query("UPDATE turn SET lease_until = now() - interval '1 hour' WHERE id = $1")
        .bind(a)
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(renew_leases(&w.pool, A, LEASE).await.unwrap(), vec![(b, 2)]);
    let lease = get(&w.pool, a).await.unwrap().unwrap().lease_until;
    assert!(
        lease < chrono::Utc::now(),
        "a taken-over row's lease was renewed"
    );
}

#[tokio::test]
async fn an_inline_write_that_waits_behind_a_taker_reports_fenced_not_false() {
    let w = world().await;
    let id = row(&w, "k1", true).await;
    let mut tx1 = w.pool.begin().await.unwrap();
    assert!(take_over(&mut *tx1, id, B, LEASE).await.unwrap());
    let pool = w.pool.clone();
    let h = tokio::spawn(async move { set_end_routed(&pool, &Fence::fresh(id, A)).await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!h.is_finished(), "the write did not wait for the taker");
    tx1.commit().await.unwrap();
    assert!(fenced(h.await.unwrap()));
    assert!(get(&w.pool, id)
        .await
        .unwrap()
        .unwrap()
        .end_routed_at
        .is_none());
}

/// Runs `write` while a taker holds the row lock (taken over, not yet committed): the write must wait, then report `Fenced`.
async fn waits_behind_a_taker_then_fenced<F, Fut>(running: bool, write: F)
where
    F: FnOnce(PgPool, Uuid) -> Fut,
    Fut: std::future::Future<Output = Result<bool, FenceError>> + Send + 'static,
{
    let w = world().await;
    let id = row(&w, "k1", running).await;
    let mut tx1 = w.pool.begin().await.unwrap();
    assert!(take_over(&mut *tx1, id, B, LEASE).await.unwrap());
    let h = tokio::spawn(write(w.pool.clone(), id));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!h.is_finished(), "the write did not wait for the taker");
    tx1.commit().await.unwrap();
    assert!(fenced(h.await.unwrap()));
    let row = get(&w.pool, id).await.unwrap().unwrap();
    assert_eq!(row.owner_instance, B);
    assert_ne!(row.state, TurnState::Ended);
}

#[tokio::test]
async fn end_that_waits_behind_a_taker_reports_fenced_not_false() {
    waits_behind_a_taker_then_fenced(true, |pool, id| async move {
        end(&pool, &Fence::fresh(id, A), EndReason::Completed).await
    })
    .await;
}

#[tokio::test]
async fn mark_running_that_waits_behind_a_taker_reports_fenced_not_false() {
    waits_behind_a_taker_then_fenced(false, |pool, id| async move {
        mark_running(&pool, &Fence::fresh(id, A), LEASE).await
    })
    .await;
}

#[tokio::test]
async fn end_if_owned_that_waits_behind_a_taker_reports_fenced_not_false() {
    waits_behind_a_taker_then_fenced(true, |pool, id| async move {
        end_if_owned(&pool, id, A, EndReason::Failed).await
    })
    .await;
}

#[tokio::test]
async fn release_inbound_turn_on_a_row_this_owner_already_ended_still_releases_the_key() {
    let w = world().await;
    let id = row(&w, "kend", true).await;
    let f = Fence::fresh(id, A);
    assert!(end(&w.pool, &f, EndReason::Completed).await.unwrap());
    let mut tx = w.pool.begin().await.unwrap();
    assert!(!release_inbound_turn(&mut tx, "c1", "kend", &f)
        .await
        .unwrap());
    tx.commit().await.unwrap();
    assert!(
        kubeclaw_store::inbound::mark_inbound_seen(&w.pool, "c1", "kend")
            .await
            .unwrap(),
        "the key was not released"
    );
}

#[tokio::test]
async fn release_inbound_turn_on_a_row_ended_under_another_owner_is_fenced_and_keeps_the_key() {
    let w = world().await;
    let id = row(&w, "kother", true).await;
    take(&w, id, Take::Plain).await;
    let taker = Fence {
        turn: id,
        owner: B,
        execution: 1,
    };
    assert!(end(&w.pool, &taker, EndReason::Completed).await.unwrap());
    let mut tx = w.pool.begin().await.unwrap();
    assert!(fenced(
        release_inbound_turn(&mut tx, "c1", "kother", &Fence::fresh(id, A)).await
    ));
    tx.rollback().await.unwrap();
    assert!(
        !kubeclaw_store::inbound::mark_inbound_seen(&w.pool, "c1", "kother")
            .await
            .unwrap(),
        "a fenced release dropped the key"
    );
}

/// A timeout on a guarded write of a live turn is classified by the row (HA-D2 round 2): `Lost` stays fenced, a row that is still the
/// fence's becomes a plain database error.
#[tokio::test]
async fn a_timeout_is_fenced_only_when_the_row_is_lost() {
    use kubeclaw_store::fence::settle_timeout;
    let w = world().await;
    let id = row(&w, "k1", true).await;
    // A guarded write that times out behind a lock held by someone else.
    let mut blocker = w.pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM turn WHERE id = $1 FOR UPDATE")
        .bind(id)
        .fetch_one(&mut *blocker)
        .await
        .unwrap();
    let mut tx = w.pool.begin().await.unwrap();
    sqlx::query("SET LOCAL lock_timeout = '200ms'")
        .execute(&mut *tx)
        .await
        .unwrap();
    let err = fence(&mut tx, &Fence::fresh(id, A)).await.unwrap_err();
    assert!(matches!(err, FenceError::TimedOut(_)), "{err:?}");
    drop(tx);
    blocker.rollback().await.unwrap();

    // Still ours: a plain database error, not fenced.
    let held = FenceError::TimedOut(sqlx::Error::Protocol("t".into()));
    let got = settle_timeout(&w.pool, &Fence::fresh(id, A), held).await;
    assert!(matches!(got, FenceError::Db(_)), "{got:?}");
    // Taken over: stays fenced.
    assert!(take_over(&w.pool, id, B, LEASE).await.unwrap());
    let lost = FenceError::TimedOut(sqlx::Error::Protocol("t".into()));
    let got = settle_timeout(&w.pool, &Fence::fresh(id, A), lost).await;
    assert!(matches!(got, FenceError::Fenced), "{got:?}");
    // A non-timeout error passes through.
    let db = FenceError::Db(sqlx::Error::Protocol("x".into()));
    assert!(matches!(
        settle_timeout(&w.pool, &Fence::fresh(id, A), db).await,
        FenceError::Db(_)
    ));
}

/// The recheck after a timed-out guarded write has three answers: the row is the fence's (or absent), it was taken over, or the
/// database cannot be asked.
#[tokio::test]
async fn timeout_verdict_distinguishes_a_held_row_a_taken_row_and_an_unreachable_database() {
    use kubeclaw_store::fence::{timeout_verdict, TimeoutVerdict};
    let w = world().await;
    let id = row(&w, "kv", true).await;
    let f = Fence::fresh(id, A);
    assert_eq!(timeout_verdict(&w.pool, &f).await, TimeoutVerdict::Ours);
    let absent = Fence::fresh(Uuid::new_v4(), A);
    assert_eq!(
        timeout_verdict(&w.pool, &absent).await,
        TimeoutVerdict::Ours
    );
    let closed = w.pool.clone();
    closed.close().await;
    assert_eq!(
        timeout_verdict(&closed, &f).await,
        TimeoutVerdict::Unreachable
    );
    let w2 = world().await;
    let id2 = row(&w2, "kv2", true).await;
    assert!(take_over(&w2.pool, id2, B, LEASE).await.unwrap());
    assert_eq!(
        timeout_verdict(&w2.pool, &Fence::fresh(id2, A)).await,
        TimeoutVerdict::Lost
    );
}

/// A takeover behind a writer's open row lock gives up after the recovery transaction's `lock_timeout`.
#[tokio::test]
async fn a_takeover_behind_a_row_lock_times_out_under_the_take_over_lock_timeout() {
    let w = world().await;
    let id = row(&w, "k1", true).await;
    let mut writer = w.pool.begin().await.unwrap();
    fence(&mut writer, &Fence::fresh(id, A)).await.unwrap(); // FOR SHARE, held open
    let mut recovery = w.pool.begin().await.unwrap();
    set_take_over_lock_timeout(&mut recovery).await.unwrap();
    let t0 = std::time::Instant::now();
    let err = take_over(&mut *recovery, id, B, LEASE).await.unwrap_err();
    let waited = t0.elapsed();
    assert_eq!(
        err.as_database_error().and_then(|d| d.code()).as_deref(),
        Some("55P03"),
        "{err:?}"
    );
    assert!(
        waited >= Duration::from_millis(1800) && waited < Duration::from_secs(3),
        "{waited:?}"
    );
    drop(recovery);
    writer.rollback().await.unwrap();
}
