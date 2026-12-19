//! `store::turn_slot` races (HA R7 Task 2). Every race is forced: an open transaction holds the admission lock, a row lock or an
//! uncommitted index entry, the contenders are started and seen blocked in `pg_locks`, and only then is the holder released.

use kubeclaw_store::fence::Fence;
use kubeclaw_store::signal::{Channel, Event, Listener};
use kubeclaw_store::turn::{self, CancelRequest, NewTurn, TurnKind, TurnState};
use kubeclaw_store::turn_slot::{
    acquire_maintenance, admission_key, admit_active, claim_queued, promote, request_cancel_scope,
    Admit, CancelScope, Caps, Promote,
};
use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
use serde_json::json;
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;
use std::time::{Duration, Instant};
use uuid::Uuid;

const LEASE: Duration = Duration::from_secs(60);
const ME: Uuid = Uuid::from_u128(1);
const CAPS: Caps = Caps {
    per_key: 8,
    per_owner: 4,
    force_queued: false,
};

struct World {
    pool: PgPool,
    g: kubeclaw_test_support::Guard,
    user: Uuid,
}

async fn world() -> World {
    let (pool, g) =
        kubeclaw_test_support::fresh_db_with(PgPoolOptions::new().max_connections(12)).await;
    insert_channel(&pool, "c1", "none").await;
    let user = insert_user(&pool, "alice", None, "active").await;
    World { pool, g, user }
}

fn new_turn(w: &World, key: &str) -> NewTurn {
    NewTurn {
        id: Uuid::new_v4(),
        kind: TurnKind::Inbound,
        channel_instance_id: "c1".into(),
        conversation_ref: key.into(),
        principal_id: w.user,
        conversation_id: None,
        source_ref: None,
        payload: Some(json!({"text": "hi"})),
        owner: ME,
        lease: LEASE,
        resume: None,
        admitted_by: Some(ME),
        owner_subject: None,
    }
}

/// Waits (polling, with a deadline) until `n` backends of this database wait for a lock.
async fn wait_blocked(pool: &PgPool, n: i64) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let blocked: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_locks l JOIN pg_stat_activity a USING (pid) \
             WHERE a.datname = current_database() AND NOT l.granted",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        if blocked >= n {
            return;
        }
        assert!(Instant::now() < deadline, "only {blocked} of {n} blocked");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// An open transaction holding the admission lock of ("c1", `key`).
async fn hold_lock(pool: &PgPool, key: &str) -> sqlx::Transaction<'static, sqlx::Postgres> {
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(admission_key("c1", key))
        .execute(&mut *tx)
        .await
        .unwrap();
    tx
}

async fn admit_tx(pool: PgPool, row: NewTurn, dedupe: Option<String>) -> Admit {
    let mut tx = pool.begin().await.unwrap();
    let out = admit_active(&mut tx, dedupe.as_deref(), &row, CAPS)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    out
}

async fn flag_tx(pool: PgPool, key: String) -> Vec<Uuid> {
    let mut tx = pool.begin().await.unwrap();
    let ids = request_cancel_scope(
        &mut tx,
        CancelScope::Conversation {
            instance: "c1",
            conversation_ref: &key,
        },
        None,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    ids
}

async fn seq_of(pool: &PgPool, id: Uuid) -> i64 {
    turn::get(pool, id).await.unwrap().unwrap().queue_seq
}

async fn flagged(pool: &PgPool, id: Uuid) -> bool {
    turn::get(pool, id)
        .await
        .unwrap()
        .unwrap()
        .cancel_requested_at
        .is_some()
}

#[tokio::test]
async fn two_admissions_for_one_key_serialise_under_the_admission_lock() {
    let w = world().await;
    let holder = hold_lock(&w.pool, "room").await;
    let (a, b) = (new_turn(&w, "room"), new_turn(&w, "room"));
    let t1 = tokio::spawn(admit_tx(w.pool.clone(), a.clone(), None));
    wait_blocked(&w.pool, 1).await;
    let t2 = tokio::spawn(admit_tx(w.pool.clone(), b.clone(), None));
    wait_blocked(&w.pool, 2).await;
    holder.commit().await.unwrap();
    assert_eq!(t1.await.unwrap(), Admit::Running);
    let Admit::Queued { queue_seq } = t2.await.unwrap() else {
        panic!("the second admission must queue");
    };
    assert!(seq_of(&w.pool, a.id).await < queue_seq);
    assert_eq!(seq_of(&w.pool, b.id).await, queue_seq);
}

#[tokio::test]
async fn a_unique_violation_demotes_to_queued_in_the_same_transaction() {
    let w = world().await;
    // Another connection has inserted `running` and not committed: invisible to the admit, but it holds the index entry.
    let mut raw = w.pool.begin().await.unwrap();
    let raw_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO turn (id, kind, channel_instance_id, conversation_ref, principal_id, state, owner_instance, lease_until, started_at) \
         VALUES ($1, 'inbound', 'c1', 'room', $2, 'running', $3, now() + interval '1 minute', now())",
    )
    .bind(raw_id)
    .bind(w.user)
    .bind(Uuid::from_u128(7))
    .execute(&mut *raw)
    .await
    .unwrap();
    let row = new_turn(&w, "room");
    let t = tokio::spawn(admit_tx(w.pool.clone(), row.clone(), Some("m-1".into())));
    wait_blocked(&w.pool, 1).await;
    raw.commit().await.unwrap();
    assert!(matches!(t.await.unwrap(), Admit::Queued { .. }));
    let stored = turn::get(&w.pool, row.id).await.unwrap().unwrap();
    assert_eq!(stored.state, TurnState::Queued);
    let seen: i64 =
        sqlx::query_scalar("SELECT count(*) FROM inbound_seen WHERE dedupe_key = 'm-1'")
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(seen, 1);
    let running: i64 = sqlx::query_scalar("SELECT count(*) FROM turn WHERE state = 'running'")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(running, 1);
}

/// `n` admissions of one key run one after the other: the first `running`, the rest `queued`.
async fn admit_n(w: &World, key: &str, n: usize) -> Vec<NewTurn> {
    let mut rows = Vec::new();
    for _ in 0..n {
        let r = new_turn(w, key);
        admit_tx(w.pool.clone(), r.clone(), None).await;
        rows.push(r);
    }
    rows
}

async fn end(pool: &PgPool, r: &NewTurn) {
    assert!(
        turn::end(pool, &Fence::fresh(r.id, ME), turn::EndReason::Completed)
            .await
            .unwrap()
    );
}

fn fence(r: &NewTurn) -> Fence {
    Fence::fresh(r.id, ME)
}

#[tokio::test]
async fn promote_takes_only_the_head_and_only_when_no_row_runs() {
    let w = world().await;
    let rows = admit_n(&w, "room", 3).await;
    for r in &rows[1..] {
        assert_eq!(
            promote(&w.pool, &fence(r), LEASE).await.unwrap(),
            Promote::NotYet
        );
    }
    end(&w.pool, &rows[0]).await;
    assert_eq!(
        promote(&w.pool, &fence(&rows[2]), LEASE).await.unwrap(),
        Promote::NotYet
    );
    assert_eq!(
        promote(&w.pool, &fence(&rows[1]), LEASE).await.unwrap(),
        Promote::Promoted
    );
    let promoted = turn::get(&w.pool, rows[1].id).await.unwrap().unwrap();
    assert_eq!(promoted.state, TurnState::Running);
    assert!(promoted.started_at.is_some());
    // Now it runs: the next row waits again.
    assert_eq!(
        promote(&w.pool, &fence(&rows[2]), LEASE).await.unwrap(),
        Promote::NotYet
    );
}

#[tokio::test]
async fn two_promotions_racing_for_a_free_slot_have_one_winner() {
    let w = world().await;
    let rows = admit_n(&w, "room", 3).await;
    end(&w.pool, &rows[0]).await;
    let (f1, f2) = (fence(&rows[1]), fence(&rows[2]));
    let (head, second) = tokio::join!(promote(&w.pool, &f1, LEASE), promote(&w.pool, &f2, LEASE));
    assert_eq!(head.unwrap(), Promote::Promoted);
    assert_eq!(second.unwrap(), Promote::NotYet);
    // Idempotent: the winner's repeat is `Promoted` again.
    assert_eq!(
        promote(&w.pool, &fence(&rows[1]), LEASE).await.unwrap(),
        Promote::Promoted
    );
    let running: i64 = sqlx::query_scalar("SELECT count(*) FROM turn WHERE state = 'running'")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(running, 1);
}

#[tokio::test]
async fn promote_classifies_flagged_ended_gone_and_taken_over_rows() {
    let w = world().await;
    let rows = admit_n(&w, "room", 3).await;
    end(&w.pool, &rows[0]).await;
    let by = w.user;
    turn::request_cancel(&w.pool, rows[1].id, by).await.unwrap();
    assert_eq!(
        promote(&w.pool, &fence(&rows[1]), LEASE).await.unwrap(),
        Promote::Cancelled { by: Some(by) }
    );
    end(&w.pool, &rows[1]).await;
    assert_eq!(
        promote(&w.pool, &fence(&rows[1]), LEASE).await.unwrap(),
        Promote::Ended
    );
    assert_eq!(
        promote(&w.pool, &Fence::fresh(Uuid::new_v4(), ME), LEASE)
            .await
            .unwrap(),
        Promote::Ended
    );
    let mut conn = w.pool.acquire().await.unwrap();
    assert!(
        claim_queued(&mut conn, &fence(&rows[2]), Uuid::from_u128(5), LEASE)
            .await
            .unwrap()
    );
    assert_eq!(
        promote(&w.pool, &fence(&rows[2]), LEASE).await.unwrap(),
        Promote::Fenced
    );
}

#[tokio::test]
async fn a_promote_racing_a_takeover_has_one_winner() {
    let w = world().await;
    let rows = admit_n(&w, "room", 2).await;
    end(&w.pool, &rows[0]).await;
    let target = rows[1].clone();
    // A row lock on the queued row: both statements start and block on it.
    let mut holder = w.pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM turn WHERE id = $1 FOR UPDATE")
        .bind(target.id)
        .execute(&mut *holder)
        .await
        .unwrap();
    let p = {
        let (pool, f) = (w.pool.clone(), fence(&target));
        tokio::spawn(async move { promote(&pool, &f, LEASE).await.unwrap() })
    };
    let c = {
        let (pool, f) = (w.pool.clone(), fence(&target));
        tokio::spawn(async move {
            let mut conn = pool.acquire().await.unwrap();
            claim_queued(&mut conn, &f, Uuid::from_u128(5), LEASE)
                .await
                .unwrap()
        })
    };
    wait_blocked(&w.pool, 2).await;
    holder.commit().await.unwrap();
    let (p, c) = (p.await.unwrap(), c.await.unwrap());
    assert!(
        (p == Promote::Promoted && !c) || (p == Promote::Fenced && c),
        "promote {p:?}, claim {c}"
    );
}

#[tokio::test]
async fn a_flag_and_an_admit_are_ordered_by_the_one_lock() {
    let w = world().await;
    // Flagger first: it flags the running row; the admit after it is not flagged.
    let a = new_turn(&w, "k1");
    admit_tx(w.pool.clone(), a.clone(), None).await;
    let holder = hold_lock(&w.pool, "k1").await;
    let flagger = tokio::spawn(flag_tx(w.pool.clone(), "k1".into()));
    wait_blocked(&w.pool, 1).await;
    let late = new_turn(&w, "k1");
    let admitter = tokio::spawn(admit_tx(w.pool.clone(), late.clone(), None));
    wait_blocked(&w.pool, 2).await;
    holder.commit().await.unwrap();
    assert_eq!(flagger.await.unwrap(), vec![a.id]);
    assert!(matches!(admitter.await.unwrap(), Admit::Queued { .. }));
    assert!(flagged(&w.pool, a.id).await);
    assert!(!flagged(&w.pool, late.id).await);

    // Admit first: the flag covers the row it wrote.
    let b = new_turn(&w, "k2");
    admit_tx(w.pool.clone(), b.clone(), None).await;
    let holder = hold_lock(&w.pool, "k2").await;
    let early = new_turn(&w, "k2");
    let admitter = tokio::spawn(admit_tx(w.pool.clone(), early.clone(), None));
    wait_blocked(&w.pool, 1).await;
    let flagger = tokio::spawn(flag_tx(w.pool.clone(), "k2".into()));
    wait_blocked(&w.pool, 2).await;
    holder.commit().await.unwrap();
    assert!(matches!(admitter.await.unwrap(), Admit::Queued { .. }));
    let mut ids = flagger.await.unwrap();
    ids.sort();
    let mut want = vec![b.id, early.id];
    want.sort();
    assert_eq!(ids, want);
    assert!(flagged(&w.pool, b.id).await && flagged(&w.pool, early.id).await);
}

/// Cancel notifications heard until a sentinel sent after the work.
async fn heard_cancels(w: &World, l: &mut Listener) -> Vec<String> {
    sqlx::query("SELECT pg_notify('kc_cancel', 'sentinel')")
        .execute(&w.pool)
        .await
        .unwrap();
    let mut got = Vec::new();
    loop {
        let ev = tokio::time::timeout(Duration::from_secs(15), l.recv())
            .await
            .expect("sentinel")
            .unwrap();
        if let Event::Notification {
            channel: Channel::Cancel,
            payload,
        } = ev
        {
            if payload == "sentinel" {
                return got;
            }
            got.push(payload);
        }
    }
}

#[tokio::test]
async fn a_flag_scope_is_one_transaction_with_its_notifies() {
    let w = world().await;
    let rows = admit_n(&w, "room", 3).await;
    let mut l = Listener::connect(w.g.url()).await.unwrap();
    let scope = CancelScope::Conversation {
        instance: "c1",
        conversation_ref: "room",
    };
    let mut tx = w.pool.begin().await.unwrap();
    let ids = request_cancel_scope(&mut tx, scope, Some(w.user))
        .await
        .unwrap();
    assert_eq!(ids.len(), 3);
    tx.rollback().await.unwrap();
    for r in &rows {
        assert!(!flagged(&w.pool, r.id).await);
    }
    assert!(heard_cancels(&w, &mut l).await.is_empty());

    let mut tx = w.pool.begin().await.unwrap();
    let ids = request_cancel_scope(&mut tx, scope, Some(w.user))
        .await
        .unwrap();
    assert!(
        heard_cancels(&w, &mut l).await.is_empty(),
        "nothing before the commit"
    );
    tx.commit().await.unwrap();
    let mut heard = heard_cancels(&w, &mut l).await;
    heard.sort();
    let mut want: Vec<String> = ids.iter().map(|i| i.to_string()).collect();
    want.sort();
    assert_eq!(heard, want);
    for r in &rows {
        let row = turn::get(&w.pool, r.id).await.unwrap().unwrap();
        assert_eq!(row.cancel_requested_by, Some(w.user));
    }
    // Already flagged rows are not flagged or notified again.
    let mut tx = w.pool.begin().await.unwrap();
    assert!(request_cancel_scope(&mut tx, scope, None)
        .await
        .unwrap()
        .is_empty());
    tx.commit().await.unwrap();
    assert!(heard_cancels(&w, &mut l).await.is_empty());
}

#[tokio::test]
async fn an_owner_scope_never_flags_another_owners_rows_or_maintenance_rows() {
    let w = world().await;
    let bob = insert_user(&w.pool, "bob", None, "active").await;
    let mine = admit_n(&w, "room", 2).await;
    let mut theirs = new_turn(&w, "room");
    theirs.principal_id = bob;
    admit_tx(w.pool.clone(), theirs.clone(), None).await;
    // Anonymous rows: one with subject "x", one with subject "y", one with none.
    let anon = |s: Option<&str>| {
        let mut r = new_turn(&w, "room");
        r.principal_id = kubeclaw_store::ANONYMOUS_PRINCIPAL;
        r.owner_subject = s.map(str::to_string);
        r
    };
    let (ax, ay, an) = (anon(Some("x")), anon(Some("y")), anon(None));
    for r in [&ax, &ay, &an] {
        admit_tx(w.pool.clone(), r.clone(), None).await;
    }
    // A maintenance row of the key (the key is held, so insert it raw) and a row of another key.
    let m = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO turn (id, kind, channel_instance_id, conversation_ref, principal_id, state, owner_instance, lease_until, started_at) \
         VALUES ($1, 'maintenance', 'c1', 'room-m', $2, 'running', $3, now() + interval '1 minute', now())",
    )
    .bind(m)
    .bind(w.user)
    .bind(ME)
    .execute(&w.pool)
    .await
    .unwrap();
    let elsewhere = new_turn(&w, "elsewhere");
    admit_tx(w.pool.clone(), elsewhere.clone(), None).await;

    let flag = |scope| {
        let pool = w.pool.clone();
        async move {
            let mut tx = pool.begin().await.unwrap();
            let ids = request_cancel_scope(&mut tx, scope, None).await.unwrap();
            tx.commit().await.unwrap();
            ids
        }
    };
    // An anonymous owner without a subject matches nothing, whatever rows carry no subject.
    let none = flag(CancelScope::Owner {
        instance: "c1",
        conversation_ref: "room",
        principal: kubeclaw_store::ANONYMOUS_PRINCIPAL,
        subject: None,
    })
    .await;
    assert!(none.is_empty());
    // Subject "x" flags only x's row.
    let x = flag(CancelScope::Owner {
        instance: "c1",
        conversation_ref: "room",
        principal: kubeclaw_store::ANONYMOUS_PRINCIPAL,
        subject: Some("x"),
    })
    .await;
    assert_eq!(x, vec![ax.id]);
    // A named owner flags its own rows of the key only (no subject), never bob's, the anonymous ones or another key's.
    let mut own = flag(CancelScope::Owner {
        instance: "c1",
        conversation_ref: "room",
        principal: w.user,
        subject: None,
    })
    .await;
    own.sort();
    let mut want: Vec<Uuid> = mine.iter().map(|r| r.id).collect();
    want.sort();
    assert_eq!(own, want);
    for (r, f) in [
        (&theirs, false),
        (&ay, false),
        (&an, false),
        (&elsewhere, false),
    ] {
        assert_eq!(flagged(&w.pool, r.id).await, f);
    }
    // Conversation and principal scopes skip maintenance rows too.
    let conv = flag(CancelScope::Conversation {
        instance: "c1",
        conversation_ref: "room-m",
    })
    .await;
    assert!(conv.is_empty());
    let all = flag(CancelScope::Principal(w.user)).await;
    assert_eq!(all, vec![elsewhere.id]);
    assert!(!flagged(&w.pool, m).await);
}

#[tokio::test]
async fn request_cancel_on_with_no_requester_records_a_null_by_and_keeps_the_first_requester() {
    let w = world().await;
    let rows = admit_n(&w, "room", 2).await;
    let mut tx = w.pool.begin().await.unwrap();
    let CancelRequest::Requested(r) = turn::request_cancel_on(&mut tx, rows[0].id, None)
        .await
        .unwrap()
    else {
        panic!("expected Requested");
    };
    assert!(r.cancel_requested_at.is_some() && r.cancel_requested_by.is_none());
    tx.commit().await.unwrap();
    // A later named request does not take over the flag.
    assert!(matches!(
        turn::request_cancel(&w.pool, rows[0].id, w.user)
            .await
            .unwrap(),
        CancelRequest::AlreadyRequested(_)
    ));
    assert_eq!(
        turn::get(&w.pool, rows[0].id)
            .await
            .unwrap()
            .unwrap()
            .cancel_requested_by,
        None
    );
    // A named first request then a system one: the name stays; a rolled-back request leaves nothing.
    let mut tx = w.pool.begin().await.unwrap();
    assert!(matches!(
        turn::request_cancel_on(&mut tx, rows[1].id, Some(w.user))
            .await
            .unwrap(),
        CancelRequest::Requested(_)
    ));
    tx.rollback().await.unwrap();
    assert!(!flagged(&w.pool, rows[1].id).await);
}

#[tokio::test]
async fn a_claim_that_lost_the_race_to_another_claim_writes_nothing() {
    let w = world().await;
    let rows = admit_n(&w, "room", 2).await;
    let (r2, r3) = (Uuid::from_u128(22), Uuid::from_u128(33));
    // Both replicas read the row as (ME, execution 0). R2 claims and has not committed.
    let stale = fence(&rows[1]);
    let mut tx2 = w.pool.begin().await.unwrap();
    assert!(claim_queued(&mut tx2, &stale, r2, LEASE).await.unwrap());
    let third = {
        let pool = w.pool.clone();
        tokio::spawn(async move {
            let mut conn = pool.acquire().await.unwrap();
            claim_queued(&mut conn, &stale, r3, LEASE).await.unwrap()
        })
    };
    wait_blocked(&w.pool, 1).await;
    tx2.commit().await.unwrap();
    assert!(!third.await.unwrap(), "R3's claim must not steal R2's row");
    let row = turn::get(&w.pool, rows[1].id).await.unwrap().unwrap();
    assert_eq!(
        (row.owner_instance, row.admitted_by, row.execution),
        (r2, Some(r2), 1)
    );
}

#[tokio::test]
async fn acquire_maintenance_is_false_on_the_index_backstop_and_leaves_no_row() {
    let w = world().await;
    // A `running` row of the key is inserted by another connection and not committed: the occupancy check cannot see it.
    let mut raw = w.pool.begin().await.unwrap();
    sqlx::query(
        "INSERT INTO turn (id, kind, channel_instance_id, conversation_ref, principal_id, state, owner_instance, lease_until, started_at) \
         VALUES ($1, 'inbound', 'c1', 'room', $2, 'running', $3, now() + interval '1 minute', now())",
    )
    .bind(Uuid::new_v4())
    .bind(w.user)
    .bind(Uuid::from_u128(7))
    .execute(&mut *raw)
    .await
    .unwrap();
    let mut m = new_turn(&w, "room");
    m.kind = TurnKind::Maintenance;
    m.payload = None;
    let id = m.id;
    let t = {
        let pool = w.pool.clone();
        tokio::spawn(async move {
            let mut tx = pool.begin().await.unwrap();
            let got = acquire_maintenance(&mut tx, &m, true).await.unwrap();
            tx.commit().await.unwrap();
            got
        })
    };
    // Blocked on the index entry (the admission lock was free).
    wait_blocked(&w.pool, 1).await;
    raw.commit().await.unwrap();
    assert!(!t.await.unwrap());
    assert!(turn::get(&w.pool, id).await.unwrap().is_none());
}

async fn lock_timeout(conn: &mut sqlx::PgConnection) -> String {
    sqlx::query_scalar("SELECT current_setting('lock_timeout')")
        .fetch_one(conn)
        .await
        .unwrap()
}

#[tokio::test]
async fn lock_timeout_is_restored_after_admit_active_and_request_cancel_scope() {
    let w = world().await;
    let mut tx = w.pool.begin().await.unwrap();
    sqlx::query("SET LOCAL lock_timeout = '7s'")
        .execute(&mut *tx)
        .await
        .unwrap();
    admit_active(&mut tx, None, &new_turn(&w, "room"), CAPS)
        .await
        .unwrap();
    assert_eq!(lock_timeout(&mut tx).await, "7s");
    let scope = CancelScope::Conversation {
        instance: "c1",
        conversation_ref: "room",
    };
    assert_eq!(
        request_cancel_scope(&mut tx, scope, None)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(lock_timeout(&mut tx).await, "7s");
    tx.commit().await.unwrap();
}

/// Carry of the Task 2 review: two flag statements over overlapping rows must lock them in one order (by id), or they deadlock. A
/// held row lock on the HIGHEST id forces the flag to take every lower row first and wait there; the holder then finds the lowest
/// row locked (NOWAIT refuses), which an unordered statement does not guarantee.
#[tokio::test]
async fn a_flag_statement_locks_its_rows_in_id_order() {
    let w = world().await;
    let mut ids: Vec<Uuid> = Vec::new();
    for key in ["ord-a", "ord-b", "ord-c"] {
        let row = new_turn(&w, key);
        ids.push(row.id);
        admit_tx(w.pool.clone(), row, None).await;
    }
    ids.sort();
    let (low, high) = (ids[0], ids[2]);
    let mut holder = w.pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM turn WHERE id = $1 FOR UPDATE")
        .bind(high)
        .execute(&mut *holder)
        .await
        .unwrap();
    let flagger = async {
        let mut tx = w.pool.begin().await.unwrap();
        let flagged = request_cancel_scope(&mut tx, CancelScope::Principal(w.user), None)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        flagged
    };
    let release = async {
        wait_blocked(&w.pool, 1).await;
        let refused = sqlx::query("SELECT 1 FROM turn WHERE id = $1 FOR UPDATE NOWAIT")
            .bind(low)
            .execute(&mut *holder)
            .await;
        assert!(
            refused.is_err(),
            "the flag already holds the lowest row while it waits for the highest"
        );
        holder.rollback().await.unwrap();
    };
    let (flagged, ()) = tokio::join!(flagger, release);
    assert_eq!(flagged.len(), 3);
}
