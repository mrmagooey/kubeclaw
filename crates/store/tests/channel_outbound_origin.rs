//! Fix wave A of HA R9 (migration 0118): the origin session of a stored frame and its effective target, the approvals test on that
//! target, the drain's read per target, a Start or End of a conversation that has no row yet (a turn row stands in), and the kind-aware
//! expiry and waiting counts.

use chrono::Duration as Dur;
use kubeclaw_store::channel_outbound::{
    due_sent_resends_to, enqueue_frame, expire_older_than, mark_sent, unsent_for_instance,
    unsent_for_sessions, waiting_frames, Enqueued, FrameKind, NewFrame,
};
use kubeclaw_store::channel_session::{effective, register, NewSession};
use kubeclaw_store::conversation::load_or_create_conversation;
use kubeclaw_store::coordinator_instance::{register as register_replica, NewInstance};
use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
use serde_json::json;
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;
use std::time::{Duration, Instant};
use uuid::Uuid;

const REF: &str = "room";

async fn world() -> (PgPool, kubeclaw_test_support::Guard) {
    let (pool, g) =
        kubeclaw_test_support::fresh_db_with(PgPoolOptions::new().max_connections(8)).await;
    insert_channel(&pool, "c1", "none").await;
    load_or_create_conversation(&pool, "c1", REF).await.unwrap();
    (pool, g)
}

async fn replica(pool: &PgPool) -> Uuid {
    let id = Uuid::new_v4();
    register_replica(
        pool,
        &NewInstance {
            id,
            pod_name: "p".into(),
            pod_ip: "10.0.0.7".into(),
            gateway_port: 1,
            admin_port: 2,
            grpc_port: 3,
            tls: false,
            binary_version: "0.1.0".into(),
            schema_version: 118,
            mode: "active".into(),
        },
    )
    .await
    .unwrap();
    id
}

/// A session of `c1` on `replica`; returns its uuid. Sessions get increasing `attach_seq` in call order.
async fn session(pool: &PgPool, replica: Uuid, approvals: bool) -> Uuid {
    let id = Uuid::new_v4();
    register(
        pool,
        &NewSession {
            session_id: id,
            channel_instance_id: "c1",
            instance: replica,
            features: json!({"approvals": approvals}),
            credential_hash: "h",
        },
    )
    .await
    .unwrap();
    id
}

fn frame<'a>(turn: &'a str, kind: FrameKind, origin: Option<Uuid>) -> NewFrame<'a> {
    NewFrame {
        instance: "c1",
        turn_id: turn,
        kind,
        conversation_ref: REF,
        frame: turn.as_bytes(),
        redeliver: false,
        require_session: false,
        require_approvals: false,
        origin_session: origin,
    }
}

async fn put(pool: &PgPool, f: &NewFrame<'_>) -> Enqueued {
    let mut conn = pool.acquire().await.unwrap();
    enqueue_frame(&mut conn, f).await.unwrap()
}

fn id_of(e: Enqueued) -> i64 {
    match e {
        Enqueued::Stored { id } => id,
        other => panic!("not stored: {other:?}"),
    }
}

async fn make_dead(pool: &PgPool, replica: Uuid) {
    sqlx::query("UPDATE coordinator_instance SET last_seen_at = now() - interval '20 seconds' WHERE id = $1")
        .bind(replica)
        .execute(pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn migration_0118_adds_a_nullable_origin_session_without_a_foreign_key() {
    let (pool, _g) = world().await;
    let (nullable, fks): (String, i64) = sqlx::query_as(
        "SELECT (SELECT is_nullable FROM information_schema.columns WHERE table_name = 'channel_outbound' AND column_name = 'origin_session'), \
                (SELECT count(*) FROM information_schema.table_constraints WHERE table_name = 'channel_outbound' AND constraint_type = 'FOREIGN KEY' \
                    AND constraint_name LIKE '%origin%')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((nullable.as_str(), fks), ("YES", 0));
    let id = id_of(put(&pool, &frame("t1", FrameKind::Start, None)).await);
    let origin: Option<Uuid> =
        sqlx::query_scalar("SELECT origin_session FROM channel_outbound WHERE id = $1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(origin, None);
}

#[tokio::test]
async fn the_effective_target_is_the_origin_while_alive_else_the_current_session() {
    let (pool, _g) = world().await;
    let (ra, rb) = (replica(&pool).await, replica(&pool).await);
    let older = session(&pool, ra, false).await;
    let newer = session(&pool, rb, false).await;
    let origin_row = id_of(put(&pool, &frame("t1", FrameKind::Start, Some(older))).await);
    let unpinned = id_of(put(&pool, &frame("t2", FrameKind::Start, None)).await);
    let target_of = |rows: &[kubeclaw_store::channel_outbound::FrameRow], id: i64| {
        rows.iter().find(|r| r.id == id).unwrap().target
    };
    let rows = unsent_for_instance(&pool, "c1", 10).await.unwrap();
    assert_eq!(target_of(&rows, origin_row), Some(older));
    assert_eq!(target_of(&rows, unpinned), Some(newer));
    assert_eq!(
        effective(&pool, "c1", Some(older))
            .await
            .unwrap()
            .unwrap()
            .session_id,
        older
    );
    assert_eq!(
        effective(&pool, "c1", None)
            .await
            .unwrap()
            .unwrap()
            .session_id,
        newer
    );

    // The origin's replica dies: its rows fall back to the current session.
    make_dead(&pool, ra).await;
    let rows = unsent_for_instance(&pool, "c1", 10).await.unwrap();
    assert_eq!(target_of(&rows, origin_row), Some(newer));
    // The origin's row is deleted (an origin that never existed reads the same).
    kubeclaw_store::channel_session::unregister(&pool, newer)
        .await
        .unwrap();
    let rows = unsent_for_instance(&pool, "c1", 10).await.unwrap();
    assert_eq!(
        target_of(&rows, origin_row),
        None,
        "no alive session at all"
    );
    let ghost = id_of(put(&pool, &frame("t3", FrameKind::Start, Some(Uuid::new_v4()))).await);
    let rb2 = replica(&pool).await;
    let third = session(&pool, rb2, false).await;
    let rows = unsent_for_instance(&pool, "c1", 10).await.unwrap();
    assert_eq!(target_of(&rows, ghost), Some(third));
    assert_eq!(
        effective(&pool, "c1", Some(older))
            .await
            .unwrap()
            .unwrap()
            .session_id,
        third
    );
}

#[tokio::test]
async fn unsent_for_sessions_returns_only_rows_for_those_targets_and_the_limit_applies_after() {
    let (pool, _g) = world().await;
    let (ra, rb) = (replica(&pool).await, replica(&pool).await);
    let s1 = session(&pool, ra, false).await;
    let s2 = session(&pool, rb, false).await;
    // Ten rows for s1 first, then two for s2 (the current session).
    for i in 0..10 {
        id_of(put(&pool, &frame(&format!("a{i}"), FrameKind::Start, Some(s1))).await);
    }
    let b0 = id_of(put(&pool, &frame("b0", FrameKind::Start, None)).await);
    let b1 = id_of(put(&pool, &frame("b1", FrameKind::Start, Some(s2))).await);
    let got = unsent_for_sessions(&pool, "c1", &[s2], 2).await.unwrap();
    assert_eq!(got.iter().map(|r| r.id).collect::<Vec<_>>(), vec![b0, b1]);
    let got = unsent_for_sessions(&pool, "c1", &[s1], 100).await.unwrap();
    assert_eq!(got.len(), 10);
    assert!(unsent_for_sessions(&pool, "c1", &[], 100)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        unsent_for_instance(&pool, "c1", 100).await.unwrap().len(),
        12
    );
}

#[tokio::test]
async fn require_approvals_reads_the_features_of_the_effective_target() {
    let (pool, _g) = world().await;
    let (ra, rb) = (replica(&pool).await, replica(&pool).await);
    // The older session declared approvals; the newer (current) one did not.
    let older = session(&pool, ra, true).await;
    let _newer = session(&pool, rb, false).await;
    let mut f = frame("t1", FrameKind::ApprovalRequest, Some(older));
    f.require_session = true;
    f.require_approvals = true;
    id_of(put(&pool, &f).await);
    // Unpinned: the current session has no approvals.
    let mut g = frame("t2", FrameKind::ApprovalRequest, None);
    g.require_session = true;
    g.require_approvals = true;
    assert_eq!(put(&pool, &g).await, Enqueued::NoSession);
    // The origin's replica dies: the target is the current session again, without approvals.
    make_dead(&pool, ra).await;
    let mut h = frame("t3", FrameKind::ApprovalRequest, Some(older));
    h.require_session = true;
    h.require_approvals = true;
    assert_eq!(put(&pool, &h).await, Enqueued::NoSession);
    // The reverse: an origin without the feature, a current session with it.
    let (rc, rd) = (replica(&pool).await, replica(&pool).await);
    let plain = session(&pool, rc, false).await;
    let _current = session(&pool, rd, true).await;
    let mut k = frame("t4", FrameKind::ApprovalRequest, Some(plain));
    k.require_session = true;
    k.require_approvals = true;
    assert_eq!(put(&pool, &k).await, Enqueued::NoSession);
}

#[tokio::test]
async fn a_sent_unacked_end_is_resent_on_its_effective_target() {
    let (pool, _g) = world().await;
    let (ra, rb) = (replica(&pool).await, replica(&pool).await);
    let older = session(&pool, ra, false).await;
    let newer = session(&pool, rb, false).await;
    let mut f = frame("t1", FrameKind::End, Some(older));
    f.redeliver = true;
    let id = id_of(put(&pool, &f).await);
    assert!(mark_sent(&pool, id).await.unwrap());
    let later = chrono::Utc::now() + Dur::hours(2);
    let rows = due_sent_resends_to(&pool, &[older, newer], later, 10)
        .await
        .unwrap();
    assert_eq!((rows.len(), rows[0].target), (1, older));
    assert!(due_sent_resends_to(&pool, &[newer], later, 10)
        .await
        .unwrap()
        .is_empty());
    make_dead(&pool, ra).await;
    let rows = due_sent_resends_to(&pool, &[newer], later, 10)
        .await
        .unwrap();
    assert_eq!((rows.len(), rows[0].target), (1, newer));
}

async fn turn_row(pool: &PgPool, id: Uuid, kind: &str, conv_ref: &str) {
    let user = insert_user(pool, &format!("u-{id}"), None, "active").await;
    sqlx::query(
        "INSERT INTO turn (id, kind, channel_instance_id, conversation_ref, principal_id, state, owner_instance, lease_until) \
         VALUES ($1, $2, 'c1', $3, $4, 'running', $5, now() + interval '1 minute')",
    )
    .bind(id)
    .bind(kind)
    .bind(conv_ref)
    .bind(user)
    .bind(Uuid::from_u128(9))
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn a_start_or_end_needs_no_conversation_row_when_a_turn_row_exists() {
    let (pool, _g) = world().await;
    let turn = Uuid::new_v4();
    turn_row(&pool, turn, "inbound", "brand-new").await;
    let t = turn.to_string();
    for kind in [FrameKind::Start, FrameKind::End] {
        let mut f = frame(&t, kind, None);
        f.conversation_ref = "brand-new";
        id_of(put(&pool, &f).await);
        assert_eq!(put(&pool, &f).await, Enqueued::Existing, "{kind:?} dedupes");
    }
    // Only Start and End are relaxed.
    let mut f = frame(&t, FrameKind::ApprovalRequest, None);
    f.conversation_ref = "brand-new";
    assert_eq!(put(&pool, &f).await, Enqueued::NoConversation);
    // A maintenance turn does not stand in, and neither does a turn id nobody inserted.
    let m = Uuid::new_v4();
    turn_row(&pool, m, "maintenance", "other-room").await;
    for id in [
        m.to_string(),
        Uuid::new_v4().to_string(),
        "not-a-uuid".to_string(),
    ] {
        let mut f = frame(&id, FrameKind::Start, None);
        f.conversation_ref = "brand-new";
        assert_eq!(put(&pool, &f).await, Enqueued::NoConversation, "{id}");
    }
}

#[tokio::test]
async fn an_erase_deleting_the_turn_row_serialises_with_the_end_enqueue_and_leaves_no_row() {
    let (pool, _g) = world().await;
    let turn = Uuid::new_v4();
    turn_row(&pool, turn, "inbound", "brand-new").await;
    // The erase's side: the turn row is deleted in an open transaction.
    let mut erase = pool.begin().await.unwrap();
    sqlx::query("DELETE FROM turn WHERE id = $1")
        .bind(turn)
        .execute(&mut *erase)
        .await
        .unwrap();
    let p2 = pool.clone();
    let t = turn.to_string();
    let enqueue = tokio::spawn(async move {
        let mut f = frame(&t, FrameKind::End, None);
        f.conversation_ref = "brand-new";
        let mut conn = p2.acquire().await.unwrap();
        enqueue_frame(&mut conn, &f).await.unwrap()
    });
    // The enqueue is seen waiting for the turn row's lock (forced, not timed).
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let row_wait = kubeclaw_test_support::locks::LockWait {
            event: Some("transactionid"),
            query_like: None,
        };
        let waiting = kubeclaw_test_support::locks::waiting(&pool, row_wait).await;
        if waiting > 0 {
            break;
        }
        assert!(Instant::now() < deadline, "the enqueue never waited");
        tokio::task::yield_now().await;
    }
    erase.commit().await.unwrap();
    assert_eq!(enqueue.await.unwrap(), Enqueued::NoConversation);
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM channel_outbound")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n, 0);
}

#[tokio::test]
async fn expiry_reports_the_kind_of_every_expired_row_and_waiting_frames_count_the_non_end_kinds() {
    let (pool, _g) = world().await;
    for (t, kind) in [
        ("t1", FrameKind::Start),
        ("t2", FrameKind::End),
        ("t3", FrameKind::ApprovalRequest),
        ("t4", FrameKind::Redact),
    ] {
        id_of(put(&pool, &frame(t, kind, None)).await);
    }
    id_of(put(&pool, &frame("t5", FrameKind::Start, None)).await);
    let waiting = waiting_frames(&pool).await.unwrap();
    let by_kind: Vec<(&str, i64)> = waiting
        .iter()
        .map(|w| (w.kind.as_str(), w.waiting))
        .collect();
    assert_eq!(
        by_kind,
        vec![("approval_request", 1), ("redact", 1), ("start", 2)]
    );
    assert!(waiting.iter().all(|w| w.oldest_age_secs.is_some()));
    sqlx::query("UPDATE channel_outbound SET enqueued_at = now() - interval '2 hours' WHERE turn_id IN ('t1', 't2', 't3', 't4')")
        .execute(&pool)
        .await
        .unwrap();
    let gone = expire_older_than(&pool, Dur::hours(1)).await.unwrap();
    let mut kinds: Vec<&str> = gone.iter().map(|g| g.2.as_str()).collect();
    kinds.sort();
    assert_eq!(kinds, vec!["approval_request", "end", "redact", "start"]);
    let waiting = waiting_frames(&pool).await.unwrap();
    assert_eq!(waiting.len(), 1);
    assert_eq!((waiting[0].kind.as_str(), waiting[0].waiting), ("start", 1));
}
