//! `store::turn_slot` (HA R7 Task 2): admission, the dedupe key, the caps, maintenance holders, the queue claim and the slot index.

use kubeclaw_store::turn::{
    self, claim_recoverable_excluding, insert_running, ClaimScope, InsertRunning, NewTurn,
    TurnKind, TurnState,
};
use kubeclaw_store::turn_slot::{
    acquire_maintenance, admission_key, admit_active, claim_queued, clear_admitted_by, key_hash,
    Admit, Caps,
};
use kubeclaw_store::{fence::Fence, ANONYMOUS_PRINCIPAL};
use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
use serde_json::json;
use sqlx::PgPool;
use std::time::Duration;
use uuid::Uuid;

const LEASE: Duration = Duration::from_secs(60);
const ME: Uuid = Uuid::from_u128(1);
const OTHER: Uuid = Uuid::from_u128(2);
const CAPS: Caps = Caps {
    per_key: 8,
    per_owner: 4,
    force_queued: false,
};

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

fn new_turn(principal: Uuid, key: &str, owner: Uuid) -> NewTurn {
    NewTurn {
        id: Uuid::new_v4(),
        kind: TurnKind::Inbound,
        channel_instance_id: "c1".into(),
        conversation_ref: key.into(),
        principal_id: principal,
        conversation_id: None,
        source_ref: None,
        payload: Some(json!({"text": "hi"})),
        owner,
        lease: LEASE,
        resume: None,
        admitted_by: Some(owner),
        owner_subject: None,
    }
}

async fn admit(w: &World, row: &NewTurn, dedupe: Option<&str>, caps: Caps) -> Admit {
    let mut tx = w.pool.begin().await.unwrap();
    let out = admit_active(&mut tx, dedupe, row, caps).await.unwrap();
    tx.commit().await.unwrap();
    out
}

async fn end_row(pool: &PgPool, id: Uuid) {
    sqlx::query(
        "UPDATE turn SET state = 'ended', end_reason = 'completed', ended_at = now() WHERE id = $1",
    )
    .bind(id)
    .execute(pool)
    .await
    .unwrap();
}

async fn state_of(pool: &PgPool, id: Uuid) -> TurnState {
    turn::get(pool, id).await.unwrap().unwrap().state
}

#[tokio::test]
async fn admit_active_runs_the_first_and_queues_the_rest_in_queue_seq_order() {
    let w = world().await;
    let rows: Vec<NewTurn> = (0..4).map(|_| new_turn(w.user, "room", ME)).collect();
    let mut seqs = Vec::new();
    for (i, r) in rows.iter().enumerate() {
        match admit(&w, r, None, CAPS).await {
            Admit::Running => assert_eq!(i, 0),
            Admit::Queued { queue_seq } => {
                assert!(i > 0);
                seqs.push(queue_seq);
            }
            other => panic!("unexpected {other:?}"),
        }
    }
    assert!(seqs.windows(2).all(|p| p[0] < p[1]), "{seqs:?}");
    assert_eq!(state_of(&w.pool, rows[0].id).await, TurnState::Running);
    for r in &rows[1..] {
        assert_eq!(state_of(&w.pool, r.id).await, TurnState::Queued);
    }
    // Another key is independent.
    assert_eq!(
        admit(&w, &new_turn(w.user, "other", ME), None, CAPS).await,
        Admit::Running
    );
}

#[tokio::test]
async fn a_newcomer_never_jumps_a_queued_head_even_when_the_slot_is_free() {
    let w = world().await;
    let (a, b, c) = (
        new_turn(w.user, "room", ME),
        new_turn(w.user, "room", ME),
        new_turn(w.user, "room", ME),
    );
    assert_eq!(admit(&w, &a, None, CAPS).await, Admit::Running);
    assert!(matches!(
        admit(&w, &b, None, CAPS).await,
        Admit::Queued { .. }
    ));
    end_row(&w.pool, a.id).await;
    // No row runs, a queued head waits for its promotion: the newcomer queues behind it.
    assert!(matches!(
        admit(&w, &c, None, CAPS).await,
        Admit::Queued { .. }
    ));
    assert_eq!(state_of(&w.pool, b.id).await, TurnState::Queued);
    assert_eq!(state_of(&w.pool, c.id).await, TurnState::Queued);
}

#[tokio::test]
async fn the_caps_are_per_key_and_per_owner_and_a_refused_admit_records_no_dedupe_key() {
    let w = world().await;
    let u2 = insert_user(&w.pool, "bob", None, "active").await;
    let u3 = insert_user(&w.pool, "carol", None, "active").await;
    let caps = Caps {
        per_key: 3,
        per_owner: 2,
        force_queued: false,
    };
    assert_eq!(
        admit(&w, &new_turn(w.user, "room", ME), None, caps).await,
        Admit::Running
    );
    // The running row does not count against the owner's queue slots.
    for k in ["a1", "a2"] {
        let r = new_turn(w.user, "room", ME);
        assert!(matches!(
            admit(&w, &r, Some(k), caps).await,
            Admit::Queued { .. }
        ));
    }
    assert_eq!(
        admit(&w, &new_turn(w.user, "room", ME), Some("a3"), caps).await,
        Admit::OwnerCap
    );
    assert!(matches!(
        admit(&w, &new_turn(u2, "room", ME), Some("b1"), caps).await,
        Admit::Queued { .. }
    ));
    // Three queued: the key is full for anyone.
    assert_eq!(
        admit(&w, &new_turn(u3, "room", ME), Some("c1"), caps).await,
        Admit::QueueFull
    );
    let kept: Vec<String> =
        sqlx::query_scalar("SELECT dedupe_key FROM inbound_seen ORDER BY dedupe_key")
            .fetch_all(&w.pool)
            .await
            .unwrap();
    assert_eq!(kept, vec!["a1", "a2", "b1"]);
    // Another key has its own caps.
    assert_eq!(
        admit(&w, &new_turn(w.user, "elsewhere", ME), None, caps).await,
        Admit::Running
    );
}

#[tokio::test]
async fn anonymous_owners_with_different_subjects_have_separate_caps_and_a_null_subject_matches_no_anonymous_owner(
) {
    let w = world().await;
    let caps = Caps {
        per_key: 20,
        per_owner: 1,
        force_queued: false,
    };
    let anon = |subject: Option<&str>| {
        let mut r = new_turn(ANONYMOUS_PRINCIPAL, "room", ME);
        r.owner_subject = subject.map(str::to_string);
        r
    };
    assert_eq!(
        admit(&w, &anon(Some("x")), None, caps).await,
        Admit::Running
    );
    // A queued anonymous row with no subject (a legacy row) is nobody's.
    assert!(matches!(
        admit(&w, &anon(None), None, caps).await,
        Admit::Queued { .. }
    ));
    let x = anon(Some("x"));
    assert!(matches!(
        admit(&w, &x, None, caps).await,
        Admit::Queued { .. }
    ));
    assert_eq!(
        admit(&w, &anon(Some("x")), None, caps).await,
        Admit::OwnerCap
    );
    // Another subject has its own cap.
    assert!(matches!(
        admit(&w, &anon(Some("y")), None, caps).await,
        Admit::Queued { .. }
    ));
    assert_eq!(
        admit(&w, &anon(Some("y")), None, caps).await,
        Admit::OwnerCap
    );
    // The same principal with a named user is a different owner again.
    assert!(matches!(
        admit(&w, &new_turn(w.user, "room", ME), None, caps).await,
        Admit::Queued { .. }
    ));
}

#[tokio::test]
async fn a_duplicate_key_is_admitted_once() {
    let w = world().await;
    let (a, b) = (new_turn(w.user, "room", ME), new_turn(w.user, "room", ME));
    let run = |row: NewTurn| {
        let pool = w.pool.clone();
        async move {
            let mut tx = pool.begin().await.unwrap();
            let out = admit_active(&mut tx, Some("m-1"), &row, CAPS)
                .await
                .unwrap();
            tx.commit().await.unwrap();
            out
        }
    };
    let (x, y) = tokio::join!(run(a), run(b));
    let mut outs = [x, y];
    outs.sort_by_key(|o| matches!(o, Admit::Duplicate));
    assert_eq!(outs[0], Admit::Running);
    assert_eq!(outs[1], Admit::Duplicate);
    let seen: i64 =
        sqlx::query_scalar("SELECT count(*) FROM inbound_seen WHERE dedupe_key = 'm-1'")
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(seen, 1);
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM turn")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(rows, 1);
}

#[tokio::test]
async fn key_hash_matches_the_trigger_payload_for_non_ascii_instances_and_refs() {
    let w = world().await;
    for (i, r) in [
        ("c1", "room"),
        ("c1", ""),
        ("a:b", "c"),
        ("a", "b:c"),
        ("kanäl ☃", "héllo ☃"),
        ("", "x"),
    ] {
        let sql: String = sqlx::query_scalar(
            "SELECT encode(sha256(convert_to(octet_length($1)::text || ':' || $1 || ':' || $2, 'UTF8')), 'hex')",
        )
        .bind(i)
        .bind(r)
        .fetch_one(&w.pool)
        .await
        .unwrap();
        assert_eq!(key_hash(i, r), sql, "({i:?}, {r:?})");
        assert_eq!(key_hash(i, r).len(), 64);
    }
    assert_ne!(key_hash("a:b", "c"), key_hash("a", "b:c"));
    assert_ne!(admission_key("a:b", "c"), admission_key("a", "b:c"));
}

fn maintenance(key: &str, user: Uuid) -> NewTurn {
    let mut r = new_turn(user, key, ME);
    r.kind = TurnKind::Maintenance;
    r.payload = None;
    r.admitted_by = None;
    r.source_ref = Some("delete".into());
    r
}

async fn acquire(w: &World, row: &NewTurn, require_empty: bool) -> bool {
    let mut tx = w.pool.begin().await.unwrap();
    let got = acquire_maintenance(&mut tx, row, require_empty)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    got
}

#[tokio::test]
async fn acquire_maintenance_needs_a_free_key_and_the_lock() {
    let w = world().await;
    let m1 = maintenance("room", w.user);
    assert!(acquire(&w, &m1, true).await);
    let held = turn::get(&w.pool, m1.id).await.unwrap().unwrap();
    assert_eq!(
        (held.kind, held.state),
        (TurnKind::Maintenance, TurnState::Running)
    );
    // A running row holds the key for both modes.
    assert!(!acquire(&w, &maintenance("room", w.user), false).await);
    assert!(!acquire(&w, &maintenance("room", w.user), true).await);
    end_row(&w.pool, m1.id).await;
    // A queued row blocks `require_empty` only.
    assert!(matches!(
        admit(&w, &new_turn(w.user, "room", ME), None, CAPS).await,
        Admit::Running
    ));
    let queued = new_turn(w.user, "room", ME);
    assert!(matches!(
        admit(&w, &queued, None, CAPS).await,
        Admit::Queued { .. }
    ));
    let running: Uuid = sqlx::query_scalar("SELECT id FROM turn WHERE state = 'running'")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    end_row(&w.pool, running).await;
    assert!(!acquire(&w, &maintenance("room", w.user), true).await);
    assert!(acquire(&w, &maintenance("room", w.user), false).await);
    // The lock: another transaction holds it, so the holder is refused although the key is free.
    let mut holder = w.pool.begin().await.unwrap();
    assert!(
        kubeclaw_store::turn_slot::try_lock_admission(&mut holder, "c1", "free")
            .await
            .unwrap()
    );
    assert!(!acquire(&w, &maintenance("free", w.user), true).await);
    holder.rollback().await.unwrap();
    assert!(acquire(&w, &maintenance("free", w.user), true).await);
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM turn WHERE conversation_ref = 'free'")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(n, 1);
}

#[tokio::test]
async fn claim_queued_sets_admitted_by_and_bumps_execution() {
    let w = world().await;
    assert_eq!(
        admit(&w, &new_turn(w.user, "room", ME), None, CAPS).await,
        Admit::Running
    );
    let q = new_turn(w.user, "room", ME);
    admit(&w, &q, None, CAPS).await;
    let mut conn = w.pool.acquire().await.unwrap();
    assert!(
        claim_queued(&mut conn, &Fence::fresh(q.id, ME), OTHER, LEASE)
            .await
            .unwrap()
    );
    let row = turn::get(&w.pool, q.id).await.unwrap().unwrap();
    assert_eq!(
        (
            row.owner_instance,
            row.admitted_by,
            row.execution,
            row.state
        ),
        (OTHER, Some(OTHER), 1, TurnState::Queued)
    );
    // The former holder's fence is stale now.
    assert!(!conn_is_held(&w.pool, &Fence::fresh(q.id, ME)).await);
    // Not queued: nothing to claim.
    let running: Uuid = sqlx::query_scalar("SELECT id FROM turn WHERE state = 'running'")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert!(
        !claim_queued(&mut conn, &Fence::fresh(running, ME), OTHER, LEASE)
            .await
            .unwrap()
    );
    assert!(
        !claim_queued(&mut conn, &Fence::fresh(Uuid::new_v4(), ME), OTHER, LEASE)
            .await
            .unwrap()
    );
}

async fn conn_is_held(pool: &PgPool, f: &Fence) -> bool {
    kubeclaw_store::fence::state(pool, f).await.unwrap() == kubeclaw_store::fence::FenceState::Held
}

#[tokio::test]
async fn clear_admitted_by_clears_only_own_queued_rows() {
    let w = world().await;
    let mut mine_run = new_turn(w.user, "k1", ME);
    mine_run.admitted_by = Some(ME);
    admit(&w, &mine_run, None, CAPS).await;
    let mine_q = new_turn(w.user, "k1", ME);
    admit(&w, &mine_q, None, CAPS).await;
    let mut theirs = new_turn(w.user, "k1", OTHER);
    theirs.admitted_by = Some(OTHER);
    admit(&w, &theirs, None, CAPS).await;
    let n = clear_admitted_by(&w.pool, ME).await.unwrap();
    assert_eq!(n, 1);
    let by = |id| {
        let pool = w.pool.clone();
        async move { turn::get(&pool, id).await.unwrap().unwrap().admitted_by }
    };
    assert_eq!(by(mine_q.id).await, None);
    assert_eq!(by(mine_run.id).await, Some(ME));
    assert_eq!(by(theirs.id).await, Some(OTHER));
}

/// The ids a claim of `scope` takes, in its own transaction (committed).
async fn claimed(w: &World, scope: &ClaimScope<'_>) -> Vec<Uuid> {
    let mut tx = w.pool.begin().await.unwrap();
    let rows = claim_recoverable_excluding(&mut tx, scope, 100, &[])
        .await
        .unwrap();
    tx.commit().await.unwrap();
    rows.iter().map(|r| r.id).collect()
}

#[tokio::test]
async fn an_inbound_written_while_draining_is_claimable_at_once() {
    let w = world().await;
    admit(&w, &new_turn(w.user, "room", OTHER), None, CAPS).await;
    let mut drained = new_turn(w.user, "room", OTHER);
    drained.admitted_by = None;
    assert!(matches!(
        admit(&w, &drained, None, CAPS).await,
        Admit::Queued { .. }
    ));
    let stored = turn::get(&w.pool, drained.id).await.unwrap().unwrap();
    assert_eq!(stored.admitted_by, None);
    let scope = ClaimScope {
        me: ME,
        dead_owners: &[],
        hold_resumable: false,
        claimable_queued: Some(Duration::from_secs(900)),
    };
    assert_eq!(claimed(&w, &scope).await, vec![drained.id]);
}

async fn raw_row(
    w: &World,
    key: &str,
    state: &str,
    owner: Uuid,
    admitted_by: Option<Uuid>,
    ended_ago: Option<f64>,
) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO turn (id, kind, channel_instance_id, conversation_ref, principal_id, state, end_reason, owner_instance, \
                           lease_until, started_at, ended_at, admitted_by) \
         VALUES ($1, 'inbound', 'c1', $2, $3, $4, CASE WHEN $4 = 'ended' THEN 'completed' END, $5, now() + interval '1 hour', \
                 CASE WHEN $4 = 'queued' THEN NULL ELSE now() END, \
                 CASE WHEN $4 = 'ended' THEN now() - make_interval(secs => $7) END, $6)",
    )
    .bind(id)
    .bind(key)
    .bind(w.user)
    .bind(state)
    .bind(owner)
    .bind(admitted_by)
    .bind(ended_ago.unwrap_or(0.0))
    .execute(&w.pool)
    .await
    .unwrap();
    id
}

#[tokio::test]
async fn claim_takes_unowned_queued_rows_dead_admitters_and_stale_heads_only_when_asked() {
    let w = world().await;
    let dead = Uuid::from_u128(99);
    let live = OTHER;
    // k-unowned: a queued row nobody holds, behind a live running row.
    raw_row(&w, "k-unowned", "running", live, Some(live), None).await;
    let unowned = raw_row(&w, "k-unowned", "queued", live, None, None).await;
    // k-live: a live admitter's fresh head behind a running row: never taken.
    raw_row(&w, "k-live", "running", live, Some(live), None).await;
    let live_head = raw_row(&w, "k-live", "queued", live, Some(live), None).await;
    // k-dead: a dead admitter's queued row (owner = admitter).
    raw_row(&w, "k-dead", "running", live, Some(live), None).await;
    let dead_row = raw_row(&w, "k-dead", "queued", dead, Some(dead), None).await;
    // k-recent: the slot became free 1 s ago: the head is not stale yet. Only the head of a key is ever stale.
    raw_row(&w, "k-recent", "ended", live, Some(live), Some(1.0)).await;
    let recent_head = raw_row(&w, "k-recent", "queued", live, Some(live), None).await;
    // k-stale: free for 6 s: the head is stale, the second row is not.
    raw_row(&w, "k-stale", "ended", live, Some(live), Some(6.0)).await;
    let stale_head = raw_row(&w, "k-stale", "queued", live, Some(live), None).await;
    let stale_second = raw_row(&w, "k-stale", "queued", live, Some(live), None).await;
    // k-running: a predecessor runs, and an old row of the key ended long ago: the head is not stale.
    raw_row(&w, "k-running", "ended", live, Some(live), Some(60.0)).await;
    raw_row(&w, "k-running", "running", live, Some(live), None).await;
    let running_head = raw_row(&w, "k-running", "queued", live, Some(live), None).await;
    // k-own: my own stale head is never taken.
    raw_row(&w, "k-own", "ended", ME, Some(ME), Some(6.0)).await;
    let own_head = raw_row(&w, "k-own", "queued", ME, Some(ME), None).await;

    let off = ClaimScope {
        me: ME,
        dead_owners: &[dead],
        hold_resumable: false,
        claimable_queued: None,
    };
    assert_eq!(claimed(&w, &off).await, vec![dead_row]);
    let on = ClaimScope {
        claimable_queued: Some(Duration::from_secs(900)),
        ..off
    };
    let got = claimed(&w, &on).await;
    let mut want = vec![unowned, dead_row, stale_head];
    want.sort();
    let mut got_sorted = got.clone();
    got_sorted.sort();
    assert_eq!(got_sorted, want);
    for never in [live_head, recent_head, stale_second, own_head, running_head] {
        assert!(!got.contains(&never), "{never} must not be claimed");
    }
}

#[tokio::test]
async fn a_stale_head_one_replica_claimed_is_not_claimable_again_by_another() {
    let w = world().await;
    let live = OTHER;
    let third = Uuid::from_u128(3);
    raw_row(&w, "k-stale", "ended", live, Some(live), Some(6.0)).await;
    let head = raw_row(&w, "k-stale", "queued", live, Some(live), None).await;
    let scope_of = |me| ClaimScope {
        me,
        dead_owners: &[],
        hold_resumable: false,
        claimable_queued: Some(Duration::from_secs(900)),
    };
    // The first replica claims the stale head and commits.
    let mut tx = w.pool.begin().await.unwrap();
    let rows = claim_recoverable_excluding(&mut tx, &scope_of(ME), 10, &[])
        .await
        .unwrap();
    assert_eq!(rows.iter().map(|r| r.id).collect::<Vec<_>>(), vec![head]);
    assert!(claim_queued(&mut tx, &Fence::of(&rows[0]), ME, LEASE)
        .await
        .unwrap());
    tx.commit().await.unwrap();
    // A third replica's pass, after that commit, must not take it back (the chain-following churn).
    assert!(claimed(&w, &scope_of(third)).await.is_empty());
    let stored = turn::get(&w.pool, head).await.unwrap().unwrap();
    assert_eq!((stored.owner_instance, stored.admitted_by), (ME, Some(ME)));
}

#[tokio::test]
async fn insert_running_maps_only_the_slot_index_violation_to_slot_busy() {
    let w = world().await;
    let first = new_turn(w.user, "room", ME);
    let mut tx = w.pool.begin().await.unwrap();
    assert_eq!(
        insert_running(&mut tx, &first).await.unwrap(),
        InsertRunning::Inserted
    );
    // The slot index: SlotBusy, and the transaction is still usable.
    let second = new_turn(w.user, "room", ME);
    assert_eq!(
        insert_running(&mut tx, &second).await.unwrap(),
        InsertRunning::SlotBusy
    );
    let other = new_turn(w.user, "other", ME);
    assert_eq!(
        insert_running(&mut tx, &other).await.unwrap(),
        InsertRunning::Inserted
    );
    // Any other violation stays an error: the same id on another key (the primary key), and an unknown principal (the foreign key).
    let mut same_id = new_turn(w.user, "third", ME);
    same_id.id = first.id;
    assert!(insert_running(&mut tx, &same_id).await.is_err());
    tx.rollback().await.unwrap();
    let mut tx = w.pool.begin().await.unwrap();
    let ghost = new_turn(Uuid::new_v4(), "ghost", ME);
    assert!(insert_running(&mut tx, &ghost).await.is_err());
    tx.rollback().await.unwrap();
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM turn")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(n, 0);
}

#[tokio::test]
async fn a_blocked_admission_lock_fails_closed_after_two_seconds_and_leaves_no_row() {
    let w = world().await;
    let mut holder = w.pool.begin().await.unwrap();
    assert!(
        kubeclaw_store::turn_slot::try_lock_admission(&mut holder, "c1", "room")
            .await
            .unwrap()
    );
    let mut tx = w.pool.begin().await.unwrap();
    let err = admit_active(&mut tx, Some("k"), &new_turn(w.user, "room", ME), CAPS)
        .await
        .unwrap_err();
    let code = err
        .as_database_error()
        .and_then(|d| d.code().map(|c| c.to_string()));
    assert_eq!(code.as_deref(), Some("55P03"), "{err}");
    tx.rollback().await.unwrap();
    holder.rollback().await.unwrap();
    let n: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM turn) + (SELECT count(*) FROM inbound_seen)",
    )
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert_eq!(n, 0);
}

#[tokio::test]
async fn a_redelivery_is_a_duplicate_even_when_the_queue_is_full_and_nothing_new_is_recorded() {
    let w = world().await;
    let caps = Caps {
        per_key: 1,
        per_owner: 1,
        force_queued: false,
    };
    assert_eq!(
        admit(&w, &new_turn(w.user, "room", ME), None, caps).await,
        Admit::Running
    );
    assert!(matches!(
        admit(&w, &new_turn(w.user, "room", ME), Some("m1"), caps).await,
        Admit::Queued { .. }
    ));
    // The key is full and the owner is at its cap: the redelivery of m1 is a Duplicate, a new message is refused.
    assert_eq!(
        admit(&w, &new_turn(w.user, "room", ME), Some("m1"), caps).await,
        Admit::Duplicate
    );
    assert_eq!(
        admit(&w, &new_turn(w.user, "room", ME), Some("m2"), caps).await,
        Admit::QueueFull
    );
    let kept: Vec<String> = sqlx::query_scalar("SELECT dedupe_key FROM inbound_seen")
        .fetch_all(&w.pool)
        .await
        .unwrap();
    assert_eq!(kept, vec!["m1"]);
}
