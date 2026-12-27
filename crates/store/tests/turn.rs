//! The durable turn table and its store module (docs/specs/2026-11-30-v2-durable-turns.md T2-T5, T12; migration 0091).

use kubeclaw_store::fence::Fence;
use kubeclaw_store::inbound::mark_inbound_seen;
use kubeclaw_store::retention::prune_turns_batch;
use kubeclaw_store::turn::*;
use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
use serde_json::json;
use sqlx::PgPool;
use std::time::Duration;
use uuid::Uuid;

const LEASE: Duration = Duration::from_secs(60);
const ME: Uuid = Uuid::from_u128(1);
const OTHER: Uuid = Uuid::from_u128(2);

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

fn new_turn(w: &World, owner: Uuid) -> NewTurn {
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
        owner,
        lease: LEASE,
        resume: None,
        admitted_by: None,
        owner_subject: None,
    }
}

/// The fence of a row as admitted: its owner at execution 0.
fn fx(t: &NewTurn) -> Fence {
    Fence::fresh(t.id, t.owner)
}

async fn admit(w: &World, key: Option<&str>, row: &NewTurn, running: bool) -> AdmitOutcome {
    let mut tx = w.pool.begin().await.unwrap();
    let out = admit_inbound_turn(&mut tx, "c1", key, row, running)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    out
}

async fn count(pool: &PgPool, sql: &str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

/// Backdates a row's lease so it counts as lapsed.
async fn lapse(w: &World, id: Uuid) {
    sqlx::query("UPDATE turn SET lease_until = now() - interval '1 second' WHERE id = $1")
        .bind(id)
        .execute(&w.pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_failing_row_insert_keeps_the_recorded_key_and_reports_key_only() {
    let w = world().await;
    sqlx::query("ALTER TABLE turn ADD CONSTRAINT test_no_rows CHECK (false) NOT VALID")
        .execute(&w.pool)
        .await
        .unwrap();
    let t = new_turn(&w, ME);
    assert!(matches!(
        admit(&w, Some("kx"), &t, false).await,
        AdmitOutcome::KeyOnly(_)
    ));
    assert!(get(&w.pool, t.id).await.unwrap().is_none());
    assert_eq!(
        count(
            &w.pool,
            "SELECT count(*) FROM inbound_seen WHERE dedupe_key = 'kx'"
        )
        .await,
        1,
        "the key write stands"
    );
}

#[tokio::test]
async fn admit_with_a_new_key_records_key_and_row() {
    let w = world().await;
    let t = new_turn(&w, ME);
    assert_eq!(
        admit(&w, Some("k1"), &t, false).await,
        AdmitOutcome::Recorded
    );
    let r = get(&w.pool, t.id).await.unwrap().unwrap();
    assert_eq!(
        (r.state, r.kind, r.owner_instance),
        (TurnState::Queued, TurnKind::Inbound, ME)
    );
    assert!(r.started_at.is_none() && r.end_reason.is_none());
    assert_eq!(r.payload, Some(json!({"text": "hello"})));
    assert_eq!(
        count(
            &w.pool,
            "SELECT count(*) FROM inbound_seen WHERE dedupe_key = 'k1'"
        )
        .await,
        1
    );
}

#[tokio::test]
async fn admit_running_sets_started_at() {
    let w = world().await;
    let t = new_turn(&w, ME);
    admit(&w, Some("k1"), &t, true).await;
    let r = get(&w.pool, t.id).await.unwrap().unwrap();
    assert_eq!(r.state, TurnState::Running);
    assert!(r.started_at.is_some());
}

#[tokio::test]
async fn admit_with_a_duplicate_key_writes_no_row() {
    let w = world().await;
    let first = new_turn(&w, ME);
    assert_eq!(
        admit(&w, Some("k1"), &first, false).await,
        AdmitOutcome::Recorded
    );
    let second = new_turn(&w, ME);
    assert_eq!(
        admit(&w, Some("k1"), &second, false).await,
        AdmitOutcome::Duplicate
    );
    assert!(get(&w.pool, second.id).await.unwrap().is_none());
    assert_eq!(count(&w.pool, "SELECT count(*) FROM turn").await, 1);
    // A key recorded by the plain gate is a duplicate here too.
    assert!(mark_inbound_seen(&w.pool, "c1", "k2").await.unwrap());
    assert_eq!(
        admit(&w, Some("k2"), &new_turn(&w, ME), false).await,
        AdmitOutcome::Duplicate
    );
}

#[tokio::test]
async fn admit_without_a_key_inserts_unconditionally() {
    let w = world().await;
    for _ in 0..2 {
        assert_eq!(
            admit(&w, None, &new_turn(&w, ME), false).await,
            AdmitOutcome::Recorded
        );
    }
    assert_eq!(count(&w.pool, "SELECT count(*) FROM turn").await, 2);
    assert_eq!(count(&w.pool, "SELECT count(*) FROM inbound_seen").await, 0);
}

#[tokio::test]
async fn a_rolled_back_admission_leaves_neither_key_nor_row() {
    let w = world().await;
    let t = new_turn(&w, ME);
    let mut tx = w.pool.begin().await.unwrap();
    admit_inbound_turn(&mut tx, "c1", Some("k1"), &t, false)
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    assert_eq!(
        count(&w.pool, "SELECT count(*) FROM turn").await
            + count(&w.pool, "SELECT count(*) FROM inbound_seen").await,
        0
    );
}

#[tokio::test]
async fn release_ends_the_row_and_frees_the_key() {
    let w = world().await;
    let t = new_turn(&w, ME);
    admit(&w, Some("k1"), &t, false).await;
    let mut tx = w.pool.begin().await.unwrap();
    assert!(release_inbound_turn(&mut tx, "c1", "k1", &fx(&t))
        .await
        .unwrap());
    tx.commit().await.unwrap();
    let r = get(&w.pool, t.id).await.unwrap().unwrap();
    assert_eq!(
        (r.state, r.end_reason),
        (TurnState::Ended, Some(EndReason::Released))
    );
    assert!(r.payload.is_none() && r.ended_at.is_some());
    // The key is free: a re-admit succeeds.
    assert_eq!(
        admit(&w, Some("k1"), &new_turn(&w, ME), false).await,
        AdmitOutcome::Recorded
    );
}

#[tokio::test]
async fn release_without_a_key_only_ends_the_row() {
    let w = world().await;
    let t = new_turn(&w, ME);
    admit(&w, None, &t, true).await;
    assert!(release(&w.pool, &fx(&t)).await.unwrap());
    assert!(!release(&w.pool, &fx(&t)).await.unwrap());
}

#[tokio::test]
async fn transitions_and_idempotent_end() {
    let w = world().await;
    let t = new_turn(&w, ME);
    admit(&w, None, &t, false).await;
    assert!(mark_running(&w.pool, &fx(&t), LEASE).await.unwrap());
    let r = get(&w.pool, t.id).await.unwrap().unwrap();
    assert_eq!((r.state, r.owner_instance), (TurnState::Running, ME));
    assert!(r.started_at.is_some());
    assert!(
        !mark_running(&w.pool, &fx(&t), LEASE).await.unwrap(),
        "only queued rows start"
    );

    assert!(end(&w.pool, &fx(&t), EndReason::Completed).await.unwrap());
    assert!(
        !end(&w.pool, &fx(&t), EndReason::Failed).await.unwrap(),
        "the first end wins"
    );
    let r = get(&w.pool, t.id).await.unwrap().unwrap();
    assert_eq!(
        (r.state, r.end_reason),
        (TurnState::Ended, Some(EndReason::Completed))
    );
    assert!(!mark_running(&w.pool, &fx(&t), LEASE).await.unwrap());
    assert!(!end(
        &w.pool,
        &Fence::fresh(Uuid::new_v4(), ME),
        EndReason::Failed
    )
    .await
    .unwrap());
}

#[tokio::test]
async fn insert_running_in_a_caller_transaction() {
    let w = world().await;
    let mut t = new_turn(&w, ME);
    t.kind = TurnKind::Scheduled;
    t.source_ref = Some("sched-1".into());
    t.payload = None;
    let mut tx = w.pool.begin().await.unwrap();
    insert_running(&mut tx, &t).await.unwrap();
    tx.rollback().await.unwrap();
    assert!(get(&w.pool, t.id).await.unwrap().is_none());
    let mut tx = w.pool.begin().await.unwrap();
    insert_running(&mut tx, &t).await.unwrap();
    tx.commit().await.unwrap();
    let r = get(&w.pool, t.id).await.unwrap().unwrap();
    assert_eq!(
        (r.state, r.kind, r.source_ref.as_deref()),
        (TurnState::Running, TurnKind::Scheduled, Some("sched-1"))
    );
    assert!(r.started_at.is_some());
}

#[tokio::test]
async fn payload_is_nulled_once_and_on_end() {
    let w = world().await;
    let t = new_turn(&w, ME);
    admit(&w, None, &t, false).await;
    assert!(null_payload(&w.pool, &fx(&t)).await.unwrap());
    assert!(!null_payload(&w.pool, &fx(&t)).await.unwrap());
    assert!(get(&w.pool, t.id).await.unwrap().unwrap().payload.is_none());
    let t2 = new_turn(&w, ME);
    admit(&w, None, &t2, false).await;
    end(&w.pool, &fx(&t2), EndReason::Failed).await.unwrap();
    assert!(get(&w.pool, t2.id)
        .await
        .unwrap()
        .unwrap()
        .payload
        .is_none());
}

#[tokio::test]
async fn renew_and_release_leases_touch_only_this_owners_unfinished_rows() {
    let w = world().await;
    let (mine, theirs, done) = (new_turn(&w, ME), new_turn(&w, OTHER), new_turn(&w, ME));
    for t in [&mine, &theirs, &done] {
        admit(&w, None, t, true).await;
    }
    end(&w.pool, &fx(&done), EndReason::Completed)
        .await
        .unwrap();
    for t in [&mine, &theirs, &done] {
        lapse(&w, t.id).await;
    }
    assert_eq!(renew_leases(&w.pool, ME, LEASE).await.unwrap().len(), 1);
    let lease = |id| get(&w.pool, id);
    // Compared against the database clock (the leases are set from it), not the test host's.
    let db_now = || async {
        sqlx::query_scalar::<_, chrono::DateTime<chrono::Utc>>("SELECT now()")
            .fetch_one(&w.pool)
            .await
            .unwrap()
    };
    assert!(lease(mine.id).await.unwrap().unwrap().lease_until > db_now().await);
    assert!(lease(theirs.id).await.unwrap().unwrap().lease_until < db_now().await);
    assert!(lease(done.id).await.unwrap().unwrap().lease_until < db_now().await);

    assert_eq!(release_leases(&w.pool, ME).await.unwrap(), 1);
    assert!(lease(mine.id).await.unwrap().unwrap().lease_until <= db_now().await);
    assert_eq!(count_unfinished(&w.pool).await.unwrap(), 2);
}

#[tokio::test]
async fn claim_lapsed_returns_only_lapsed_rows_of_other_owners_oldest_first() {
    let w = world().await;
    let (a, b, own, live, done) = (
        new_turn(&w, OTHER),
        new_turn(&w, OTHER),
        new_turn(&w, ME),
        new_turn(&w, OTHER),
        new_turn(&w, OTHER),
    );
    // Insert order a, b; `a` is made older by backdating created_at.
    for t in [&b, &a, &own, &live, &done] {
        admit(&w, None, t, true).await;
    }
    sqlx::query("UPDATE turn SET created_at = now() - interval '1 hour' WHERE id = $1")
        .bind(a.id)
        .execute(&w.pool)
        .await
        .unwrap();
    end(&w.pool, &fx(&done), EndReason::Completed)
        .await
        .unwrap();
    for t in [&a, &b, &own, &done] {
        lapse(&w, t.id).await;
    }
    let mut tx = w.pool.begin().await.unwrap();
    let rows = claim_lapsed(&mut tx, ME, 10).await.unwrap();
    assert_eq!(
        rows.iter().map(|r| r.id).collect::<Vec<_>>(),
        vec![a.id, b.id]
    );
    assert_eq!(
        rows[0].payload,
        Some(json!({"text": "hello"})),
        "full rows, payload included"
    );
    let limited = claim_lapsed(&mut tx, ME, 1).await.unwrap();
    assert_eq!(limited.len(), 1);
    // take_over makes the row this process's own.
    assert!(take_over(&mut *tx, a.id, ME, LEASE).await.unwrap());
    tx.commit().await.unwrap();
    let mut tx = w.pool.begin().await.unwrap();
    let rows = claim_lapsed(&mut tx, ME, 10).await.unwrap();
    assert_eq!(rows.iter().map(|r| r.id).collect::<Vec<_>>(), vec![b.id]);
}

#[tokio::test]
async fn claim_lapsed_skips_rows_locked_by_another_claimer() {
    let w = world().await;
    let ts: Vec<NewTurn> = (0..4).map(|_| new_turn(&w, OTHER)).collect();
    for (i, t) in ts.iter().enumerate() {
        admit(&w, None, t, true).await;
        lapse(&w, t.id).await;
        sqlx::query("UPDATE turn SET created_at = now() - make_interval(mins => $2) WHERE id = $1")
            .bind(t.id)
            .bind(10 - i as i32)
            .execute(&w.pool)
            .await
            .unwrap();
    }
    let mut tx1 = w.pool.begin().await.unwrap();
    let mut tx2 = w.pool.begin().await.unwrap();
    let first = claim_lapsed(&mut tx1, ME, 2).await.unwrap();
    let second = claim_lapsed(&mut tx2, Uuid::from_u128(3), 10)
        .await
        .unwrap();
    let ids = |v: &[TurnRow]| v.iter().map(|r| r.id).collect::<Vec<_>>();
    assert_eq!(ids(&first), vec![ts[0].id, ts[1].id]);
    assert_eq!(
        ids(&second),
        vec![ts[2].id, ts[3].id],
        "the second claimer skips the locked rows"
    );
    tx1.rollback().await.unwrap();
    tx2.rollback().await.unwrap();
}

#[tokio::test]
async fn end_routed_and_conversation_id() {
    let w = world().await;
    let t = new_turn(&w, ME);
    admit(&w, None, &t, true).await;
    let conv: Uuid = sqlx::query_scalar(
        "INSERT INTO conversation (id, channel_instance_id, conversation_ref) VALUES (gen_random_uuid(), 'c1', 'room') RETURNING id",
    )
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert!(set_conversation_id(&w.pool, &fx(&t), conv).await.unwrap());
    assert!(set_end_routed(&w.pool, &fx(&t)).await.unwrap());
    assert!(!set_end_routed(&w.pool, &fx(&t)).await.unwrap());
    let r = get(&w.pool, t.id).await.unwrap().unwrap();
    assert_eq!(r.conversation_id, Some(conv));
    assert!(r.end_routed_at.is_some());
}

#[tokio::test]
async fn principal_delete_cascades() {
    let w = world().await;
    admit(&w, None, &new_turn(&w, ME), true).await;
    sqlx::query(r#"DELETE FROM "user" WHERE id = $1"#)
        .bind(w.user)
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(count(&w.pool, "SELECT count(*) FROM turn").await, 0);
}

#[tokio::test]
async fn conversation_erase_removes_the_conversations_turn_rows() {
    let w = world().await;
    let conv: Uuid = sqlx::query_scalar(
        "INSERT INTO conversation (id, channel_instance_id, conversation_ref) VALUES (gen_random_uuid(), 'c1', 'room') RETURNING id",
    )
    .fetch_one(&w.pool)
    .await
    .unwrap();
    let (with_id, by_ref, other_room) = (
        new_turn(&w, ME),
        {
            let mut t = new_turn(&w, ME);
            t.conversation_ref = "room".into();
            t
        },
        {
            let mut t = new_turn(&w, ME);
            t.conversation_ref = "elsewhere".into();
            t
        },
    );
    for t in [&with_id, &by_ref, &other_room] {
        admit(&w, None, t, false).await;
    }
    set_conversation_id(&w.pool, &fx(&with_id), conv)
        .await
        .unwrap();
    kubeclaw_store::conversation::erase(&w.pool, "c1", "room")
        .await
        .unwrap()
        .expect("conversation existed");
    assert!(get(&w.pool, with_id.id).await.unwrap().is_none());
    assert!(get(&w.pool, by_ref.id).await.unwrap().is_none());
    assert!(get(&w.pool, other_room.id).await.unwrap().is_some());
}

#[tokio::test]
async fn retention_deletes_only_old_ended_rows() {
    let w = world().await;
    let (old_ended, new_ended, old_running, old_queued) = (
        new_turn(&w, ME),
        new_turn(&w, ME),
        new_turn(&w, ME),
        new_turn(&w, ME),
    );
    admit(&w, None, &old_ended, true).await;
    admit(&w, None, &new_ended, true).await;
    admit(&w, None, &old_running, true).await;
    admit(&w, None, &old_queued, false).await;
    end(&w.pool, &fx(&old_ended), EndReason::Completed)
        .await
        .unwrap();
    end(&w.pool, &fx(&new_ended), EndReason::Completed)
        .await
        .unwrap();
    sqlx::query("UPDATE turn SET created_at = now() - interval '60 days', started_at = now() - interval '60 days' WHERE id <> $1")
        .bind(new_ended.id)
        .execute(&w.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE turn SET ended_at = now() - interval '40 days' WHERE id = $1")
        .bind(old_ended.id)
        .execute(&w.pool)
        .await
        .unwrap();
    let day30 = Duration::from_secs(30 * 86_400);
    assert_eq!(prune_turns_batch(&w.pool, day30, 100).await.unwrap(), 1);
    assert!(get(&w.pool, old_ended.id).await.unwrap().is_none());
    for t in [&new_ended, &old_running, &old_queued] {
        assert!(get(&w.pool, t.id).await.unwrap().is_some());
    }
    assert_eq!(prune_turns_batch(&w.pool, day30, 100).await.unwrap(), 0);
}

#[tokio::test]
async fn retention_respects_the_batch_limit() {
    let w = world().await;
    for _ in 0..3 {
        let t = new_turn(&w, ME);
        admit(&w, None, &t, true).await;
        end(&w.pool, &fx(&t), EndReason::Failed).await.unwrap();
    }
    sqlx::query("UPDATE turn SET ended_at = now() - interval '40 days'")
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(
        prune_turns_batch(&w.pool, Duration::from_secs(86_400), 2)
            .await
            .unwrap(),
        2
    );
    assert_eq!(count(&w.pool, "SELECT count(*) FROM turn").await, 1);
}

#[tokio::test]
async fn check_constraints_reject_inconsistent_rows() {
    let w = world().await;
    let ins = |state: &'static str, reason: Option<&'static str>, kind: &'static str| {
        let (pool, user) = (w.pool.clone(), w.user);
        async move {
            sqlx::query(
                "INSERT INTO turn (id, kind, channel_instance_id, conversation_ref, principal_id, state, end_reason, owner_instance, lease_until) \
                 VALUES (gen_random_uuid(), $1, 'c1', 'room', $2, $3, $4, gen_random_uuid(), now())",
            )
            .bind(kind)
            .bind(user)
            .bind(state)
            .bind(reason)
            .execute(&pool)
            .await
        }
    };
    assert!(
        ins("ended", None, "inbound").await.is_err(),
        "ended needs a reason"
    );
    assert!(
        ins("running", Some("completed"), "inbound").await.is_err(),
        "a reason needs ended"
    );
    assert!(ins("ended", Some("bogus"), "inbound").await.is_err());
    assert!(ins("paused", None, "inbound").await.is_err());
    assert!(ins("running", None, "other").await.is_err());
    assert!(ins("ended", Some("interrupted"), "task_group_result")
        .await
        .is_ok());
}

#[tokio::test]
async fn partial_indexes_serve_the_scans() {
    let w = world().await;
    let mut conn = w.pool.acquire().await.unwrap();
    sqlx::query("SET enable_seqscan = off")
        .execute(&mut *conn)
        .await
        .unwrap();
    sqlx::query("SET enable_bitmapscan = off")
        .execute(&mut *conn)
        .await
        .unwrap();
    for (sql, index) in [
        ("SELECT count(*) FROM turn WHERE state <> 'ended'", "turn_unfinished_lease"),
        ("SELECT id FROM turn WHERE state = 'ended' AND ended_at < now() - interval '30 days' ORDER BY ended_at, id LIMIT 10", "turn_ended_retention"),
    ] {
        let plan: Vec<String> = sqlx::query_scalar(&format!("EXPLAIN {sql}")).fetch_all(&mut *conn).await.unwrap();
        let plan = plan.join("\n");
        assert!(plan.contains(&format!("Index Only Scan using {index} on turn")) || plan.contains(&format!("Index Scan using {index} on turn")), "{index} unused:\n{plan}");
    }
}

#[test]
fn enums_round_trip() {
    for s in ["inbound", "scheduled", "task_result", "task_group_result"] {
        assert_eq!(TurnKind::parse(s).unwrap().as_str(), s);
    }
    for s in ["queued", "running", "ended"] {
        assert_eq!(TurnState::parse(s).unwrap().as_str(), s);
    }
    for s in [
        "completed",
        "failed",
        "cancelled",
        "interrupted",
        "expired",
        "released",
    ] {
        assert_eq!(EndReason::parse(s).unwrap().as_str(), s);
    }
    assert!(EndReason::parse("nope").is_none());
}

fn link(id: Uuid) -> TurnLink {
    TurnLink {
        id,
        kind: TurnKind::Inbound,
        started_via: None,
        owner: ME,
        execution: 0,
    }
}

#[tokio::test]
async fn the_user_row_insert_nulls_the_turn_payload_in_its_own_transaction() {
    use kubeclaw_store::conversation::{
        append_user_row_for_turn, load_or_create_conversation, NewUserRow,
    };
    let w = world().await;
    let conv = load_or_create_conversation(&w.pool, "c1", "room")
        .await
        .unwrap();
    let t = new_turn(&w, ME);
    admit(&w, Some("k1"), &t, true).await;
    let content = json!("hello");
    let new_row = || NewUserRow {
        conversation: conv,
        instance: "c1",
        conversation_ref: "room",
        content: &content,
        attachment_shas: &[],
        native_identity: None,
        anonymous_inbound: false,
        sender_principal: None,
        native_message_id: None,
        retained: &[],
    };
    // A turn id with no row changes nothing; the row's payload is still there.
    append_user_row_for_turn(&w.pool, new_row(), Some(link(Uuid::new_v4())))
        .await
        .unwrap();
    assert!(get(&w.pool, t.id).await.unwrap().unwrap().payload.is_some());
    // The row's own id: message and null land together.
    let id = append_user_row_for_turn(&w.pool, new_row(), Some(link(t.id)))
        .await
        .unwrap();
    assert!(id > 0);
    let r = get(&w.pool, t.id).await.unwrap().unwrap();
    assert_eq!(
        (r.payload, r.state),
        (None, TurnState::Running),
        "nulled, not ended"
    );
}

#[tokio::test]
async fn the_schedule_transaction_variants_roll_back_together() {
    use kubeclaw_store::schedule::{
        advance_next_fire_at_tx, create_schedule, set_last_turn_id_tx, set_pending_delivery_tx,
        ScheduleWrite, Trigger,
    };
    let w = world().await;
    let id = create_schedule(
        &w.pool,
        kubeclaw_store::PrincipalId(w.user),
        "c1",
        "room",
        "p",
        Trigger::Cron("* * * * * *".into()),
    )
    .await
    .unwrap();
    let state = |pool: PgPool| async move {
        sqlx::query_as::<_, (chrono::DateTime<chrono::Utc>, Option<String>, bool)>(
            "SELECT next_fire_at, last_turn_id, pending_delivery FROM schedule WHERE id = $1",
        )
        .bind(id.0)
        .fetch_one(&pool)
        .await
        .unwrap()
    };
    let before = state(w.pool.clone()).await;
    let now = chrono::Utc::now() + chrono::Duration::seconds(30);
    let mut tx = w.pool.begin().await.unwrap();
    assert_eq!(
        advance_next_fire_at_tx(&mut tx, id, &Trigger::Cron("* * * * * *".into()), now)
            .await
            .unwrap(),
        ScheduleWrite::Applied
    );
    set_last_turn_id_tx(&mut tx, id, "t-1").await.unwrap();
    set_pending_delivery_tx(&mut tx, id, true).await.unwrap();
    drop(tx); // rolled back
    assert_eq!(state(w.pool.clone()).await, before);
    let mut tx = w.pool.begin().await.unwrap();
    let _ = advance_next_fire_at_tx(&mut tx, id, &Trigger::Cron("* * * * * *".into()), now)
        .await
        .unwrap();
    set_last_turn_id_tx(&mut tx, id, "t-1").await.unwrap();
    set_pending_delivery_tx(&mut tx, id, true).await.unwrap();
    tx.commit().await.unwrap();
    let after = state(w.pool.clone()).await;
    assert!(after.0 > before.0 && after.1.as_deref() == Some("t-1") && after.2);
    // A cancelled schedule: nothing written, and the outcome is classified on the same connection.
    kubeclaw_store::schedule::admin_cancel_schedule(
        &w.pool,
        id,
        kubeclaw_store::PrincipalId(w.user),
    )
    .await
    .unwrap();
    let mut tx = w.pool.begin().await.unwrap();
    assert_eq!(
        advance_next_fire_at_tx(&mut tx, id, &Trigger::Cron("* * * * * *".into()), now)
            .await
            .unwrap(),
        ScheduleWrite::SkippedCancelled
    );
}

/// S3-1, T1 (migration 0098): the execution epoch is 0 at insert and increases by one on EVERY re-execution under the same id: a plain
/// takeover (a young queued re-run) and a takeover for resume (a resume, a scheduled `pre_input` re-run) alike. `resume_count` moves only
/// with the second, so it cannot be the epoch.
#[tokio::test]
async fn the_execution_epoch_increases_on_every_takeover() {
    let w = world().await;
    let t = new_turn(&w, OTHER);
    admit(&w, None, &t, true).await;
    let get_row = || async { get(&w.pool, t.id).await.unwrap().unwrap() };
    let r = get_row().await;
    assert_eq!((r.execution, r.resume_count), (0, 0), "a first execution");
    assert!(take_over(&w.pool, t.id, ME, LEASE).await.unwrap());
    let r = get_row().await;
    assert_eq!(
        (r.execution, r.resume_count),
        (1, 0),
        "a plain takeover bumps the epoch only"
    );
    assert!(take_over_for_resume(&w.pool, t.id, ME, LEASE, 3)
        .await
        .unwrap());
    let r = get_row().await;
    assert_eq!(
        (r.execution, r.resume_count),
        (2, 1),
        "a takeover for resume bumps both"
    );
    // A refused takeover (no resume left) changes nothing.
    assert!(!take_over_for_resume(&w.pool, t.id, ME, LEASE, 1)
        .await
        .unwrap());
    assert_eq!(get_row().await.execution, 2);
    // A lease renewal is not a re-execution.
    renew_leases(&w.pool, ME, LEASE).await.unwrap();
    assert_eq!(get_row().await.execution, 2);
}

#[tokio::test]
async fn live_rows_lists_running_and_queued_rows_of_every_owner_in_queue_order_never_ended_ones() {
    let w = world().await;
    let bob = insert_user(&w.pool, "bob", None, "active").await;
    let (run, queued, theirs, done) = (
        new_turn(&w, ME),
        new_turn(&w, OTHER),
        NewTurn {
            principal_id: bob,
            ..new_turn(&w, OTHER)
        },
        new_turn(&w, ME),
    );
    admit(&w, None, &run, true).await;
    admit(&w, None, &queued, false).await;
    admit(&w, None, &theirs, true).await;
    admit(&w, None, &done, true).await;
    end(&w.pool, &fx(&done), EndReason::Completed)
        .await
        .unwrap();
    // The queue order wins over the admission time (`created_at` is the admitting transaction's start, which can precede a later
    // `queue_seq` taken under the admission lock): the first row gets the latest time and is still listed first.
    sqlx::query("UPDATE turn SET created_at = now() + interval '1 hour' WHERE id = $1")
        .bind(run.id)
        .execute(&w.pool)
        .await
        .unwrap();
    let all = live_rows(&w.pool, None, 100).await.unwrap();
    assert_eq!(
        all.iter().map(|r| (r.id, r.state)).collect::<Vec<_>>(),
        vec![
            (run.id, TurnState::Running),
            (queued.id, TurnState::Queued),
            (theirs.id, TurnState::Running)
        ]
    );
    let bobs = live_rows(&w.pool, Some(bob), 100).await.unwrap();
    assert_eq!(
        bobs.iter().map(|r| r.id).collect::<Vec<_>>(),
        vec![theirs.id]
    );
    assert_eq!(
        live_rows(&w.pool, None, 1).await.unwrap().len(),
        1,
        "the limit applies"
    );
}
