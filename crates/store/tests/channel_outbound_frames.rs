//! The widened outbox (migration 0117, HA-D16): `enqueue_frame`, `unsent_for_instance`, `claim`, `ack_keep` and the pins that the
//! single-mode acks functions still behave as before.

use chrono::Duration as Dur;
use kubeclaw_store::channel_outbound::{
    ack, ack_keep, backlog, claim, due_resends, enqueue, enqueue_frame, exists_for_turn,
    expire_instance, expire_older_than, mark_sent, mark_sent_by_turn, pending_for_instance,
    unsent_for_instance, EnqueueOutcome, Enqueued, FrameKind, NewFrame, MAX_WAITING_PER_INSTANCE,
};
use kubeclaw_store::channel_session::{register, NewSession};
use kubeclaw_store::conversation::load_or_create_conversation;
use kubeclaw_store::coordinator_instance::{register as register_replica, NewInstance};
use kubeclaw_test_support::fixtures::insert_channel;
use serde_json::json;
use sqlx::postgres::{PgListener, PgPoolOptions};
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

async fn attach(pool: &PgPool) -> Uuid {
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
            schema_version: 117,
            mode: "active".into(),
        },
    )
    .await
    .unwrap();
    register(
        pool,
        &NewSession {
            session_id: Uuid::new_v4(),
            channel_instance_id: "c1",
            instance: id,
            features: json!({}),
            credential_hash: "h",
        },
    )
    .await
    .unwrap();
    id
}

fn frame<'a>(turn: &'a str, kind: FrameKind, redeliver: bool, require: bool) -> NewFrame<'a> {
    NewFrame {
        instance: "c1",
        turn_id: turn,
        kind,
        conversation_ref: REF,
        frame: turn.as_bytes(),
        redeliver,
        require_session: require,
        require_approvals: false,
        origin_session: None,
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

async fn count(pool: &PgPool, filter: &str) -> i64 {
    sqlx::query_scalar(&format!(
        "SELECT count(*) FROM channel_outbound WHERE {filter}"
    ))
    .fetch_one(pool)
    .await
    .unwrap()
}

/// Waits until `n` advisory lock requests are not granted.
async fn until_waiting(pool: &PgPool, n: i64) {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' AND NOT granted",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        if waiting >= n {
            return;
        }
        assert!(Instant::now() < deadline, "no waiter appeared");
        tokio::task::yield_now().await;
    }
}

#[tokio::test]
async fn enqueue_frame_is_idempotent_per_instance_turn_kind_and_numbers_approval_frames() {
    let (pool, _g) = world().await;
    let a = id_of(put(&pool, &frame("t1", FrameKind::End, true, false)).await);
    assert_eq!(
        put(&pool, &frame("t1", FrameKind::End, true, false)).await,
        Enqueued::Existing
    );
    for kind in [FrameKind::Start, FrameKind::Redact] {
        let id = id_of(put(&pool, &frame("t1", kind, false, false)).await);
        assert!(id > a);
        assert_eq!(
            put(&pool, &frame("t1", kind, false, false)).await,
            Enqueued::Existing
        );
    }
    for _ in 0..3 {
        id_of(
            put(
                &pool,
                &frame("t1", FrameKind::ApprovalRequest, false, false),
            )
            .await,
        );
    }
    id_of(
        put(
            &pool,
            &frame("t1", FrameKind::ApprovalResolved, false, false),
        )
        .await,
    );
    let seqs: Vec<(String, i32)> =
        sqlx::query_as("SELECT kind, seq FROM channel_outbound WHERE turn_id = 't1' ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        seqs,
        [
            ("end", 0),
            ("start", 0),
            ("redact", 0),
            ("approval_request", 1),
            ("approval_request", 2),
            ("approval_request", 3),
            ("approval_resolved", 1)
        ]
        .map(|(k, s)| (k.to_string(), s))
    );
}

#[tokio::test]
async fn ids_equal_commit_order_for_two_enqueuers() {
    let (pool, _g) = world().await;
    let mut t1 = pool.begin().await.unwrap();
    let first = id_of(
        enqueue_frame(&mut t1, &frame("t1", FrameKind::Start, false, false))
            .await
            .unwrap(),
    );
    let p2 = pool.clone();
    let second = tokio::spawn(async move {
        let mut t2 = p2.begin().await.unwrap();
        let e = enqueue_frame(&mut t2, &frame("t2", FrameKind::Start, false, false))
            .await
            .unwrap();
        t2.commit().await.unwrap();
        e
    });
    until_waiting(&pool, 1).await;
    t1.commit().await.unwrap();
    let second = id_of(second.await.unwrap());
    assert!(first < second);
    let order: Vec<String> = sqlx::query_scalar("SELECT turn_id FROM channel_outbound ORDER BY id")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(order, vec!["t1", "t2"]);
}

#[tokio::test]
async fn a_frame_for_a_missing_conversation_is_not_stored() {
    let (pool, _g) = world().await;
    let mut f = frame("t1", FrameKind::End, true, false);
    f.conversation_ref = "gone";
    assert_eq!(put(&pool, &f).await, Enqueued::NoConversation);
    assert_eq!(count(&pool, "true").await, 0);
}

#[tokio::test]
async fn require_session_stores_nothing_when_no_session_is_alive() {
    let (pool, _g) = world().await;
    let req = frame("t1", FrameKind::ApprovalRequest, false, true);
    assert_eq!(put(&pool, &req).await, Enqueued::NoSession);
    assert_eq!(count(&pool, "true").await, 0);
    let replica = attach(&pool).await;
    id_of(put(&pool, &req).await);
    sqlx::query("UPDATE coordinator_instance SET stopped_at = now() WHERE id = $1")
        .bind(replica)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        put(&pool, &frame("t2", FrameKind::ApprovalRequest, false, true)).await,
        Enqueued::NoSession
    );
    // Without the requirement a waiting row is stored.
    id_of(put(&pool, &frame("t2", FrameKind::End, true, false)).await);
}

#[tokio::test]
async fn a_redact_is_stored_for_a_conversation_without_a_row_and_every_other_kind_is_not() {
    let (pool, _g) = world().await;
    let mut f = frame("redact:n1", FrameKind::Redact, false, false);
    f.conversation_ref = "brand-new";
    id_of(put(&pool, &f).await);
    for kind in [
        FrameKind::Start,
        FrameKind::End,
        FrameKind::ApprovalRequest,
        FrameKind::ApprovalResolved,
    ] {
        let mut g = frame("t1", kind, false, false);
        g.conversation_ref = "brand-new";
        assert_eq!(put(&pool, &g).await, Enqueued::NoConversation, "{kind:?}");
    }
    assert_eq!(count(&pool, "true").await, 1);
}

#[tokio::test]
async fn require_approvals_follows_the_feature_of_the_current_session_only() {
    let (pool, _g) = world().await;
    let mut f = frame("t1", FrameKind::ApprovalRequest, false, true);
    f.require_approvals = true;
    assert_eq!(put(&pool, &f).await, Enqueued::NoSession, "no session");
    attach(&pool).await;
    assert_eq!(
        put(&pool, &f).await,
        Enqueued::NoSession,
        "a session without the feature"
    );
    sqlx::query("UPDATE channel_session SET features = '{\"approvals\": true}'::jsonb")
        .execute(&pool)
        .await
        .unwrap();
    id_of(put(&pool, &f).await);
    // A newer session without the feature is the current one: an older session's feature does not count.
    attach(&pool).await;
    let mut g = frame("t2", FrameKind::ApprovalRequest, false, true);
    g.require_approvals = true;
    assert_eq!(put(&pool, &g).await, Enqueued::NoSession);
    assert_eq!(count(&pool, "true").await, 1);
}

/// Drains the notifications sent so far (a sentinel is delivered after every earlier one).
async fn heard(pool: &PgPool, l: &mut PgListener) -> Vec<String> {
    sqlx::query("SELECT pg_notify('kc_outbox', 'sentinel')")
        .execute(pool)
        .await
        .unwrap();
    let mut out = Vec::new();
    loop {
        let n = tokio::time::timeout(Duration::from_secs(10), l.recv())
            .await
            .unwrap()
            .unwrap();
        if n.payload() == "sentinel" {
            return out;
        }
        out.push(n.payload().to_string());
    }
}

#[tokio::test]
async fn enqueue_notifies_kc_outbox_on_commit_only() {
    let (pool, _g) = world().await;
    let mut l = PgListener::connect_with(&pool).await.unwrap();
    l.listen("kc_outbox").await.unwrap();
    let mut tx = pool.begin().await.unwrap();
    id_of(
        enqueue_frame(&mut tx, &frame("t1", FrameKind::Start, false, false))
            .await
            .unwrap(),
    );
    assert!(heard(&pool, &mut l).await.is_empty());
    tx.commit().await.unwrap();
    assert_eq!(heard(&pool, &mut l).await, vec!["c1"]);
    let mut tx = pool.begin().await.unwrap();
    id_of(
        enqueue_frame(&mut tx, &frame("t2", FrameKind::Start, false, false))
            .await
            .unwrap(),
    );
    tx.rollback().await.unwrap();
    assert!(heard(&pool, &mut l).await.is_empty());
    assert_eq!(count(&pool, "turn_id = 't2'").await, 0);
}

#[tokio::test]
async fn unsent_for_instance_returns_pending_unsent_rows_in_id_order_and_skips_sent_ones() {
    let (pool, _g) = world().await;
    let a = id_of(put(&pool, &frame("t1", FrameKind::Start, false, false)).await);
    let b = id_of(put(&pool, &frame("t1", FrameKind::End, true, false)).await);
    let c = id_of(put(&pool, &frame("t2", FrameKind::Redact, false, false)).await);
    let rows = unsent_for_instance(&pool, "c1", 10).await.unwrap();
    assert_eq!(rows.iter().map(|r| r.id).collect::<Vec<_>>(), vec![a, b, c]);
    assert_eq!(rows[0].kind, FrameKind::Start);
    assert_eq!(rows[0].frame, b"t1");
    assert!(rows[1].redeliver && !rows[0].redeliver);
    claim(&pool, a, Uuid::new_v4()).await.unwrap().unwrap();
    assert!(mark_sent(&pool, b).await.unwrap());
    let rows = unsent_for_instance(&pool, "c1", 10).await.unwrap();
    assert_eq!(rows.iter().map(|r| r.id).collect::<Vec<_>>(), vec![c]);
    assert!(unsent_for_instance(&pool, "other", 10)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(unsent_for_instance(&pool, "c1", 0).await.unwrap().len(), 0);
}

#[tokio::test]
async fn claim_returns_the_frame_once_and_nulls_it() {
    let (pool, _g) = world().await;
    let id = id_of(put(&pool, &frame("t1", FrameKind::Start, false, false)).await);
    let me = Uuid::new_v4();
    let (a, b) = tokio::join!(claim(&pool, id, me), claim(&pool, id, Uuid::new_v4()));
    let got = [a.unwrap(), b.unwrap()];
    assert_eq!(got.iter().flatten().count(), 1);
    assert_eq!(got.iter().flatten().next().unwrap(), b"t1");
    let (state, nulled, sent, by): (String, bool, bool, Option<Uuid>) = sqlx::query_as(
        "SELECT state, end_frame IS NULL, sent_at IS NOT NULL, claimed_by FROM channel_outbound WHERE id = $1",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((state.as_str(), nulled, sent), ("sent", true, true));
    assert!(by.is_some());
    assert!(claim(&pool, id, me).await.unwrap().is_none());
    assert!(claim(&pool, id + 1000, me).await.unwrap().is_none());
}

#[tokio::test]
async fn a_claimed_row_is_never_returned_again_after_a_simulated_crash() {
    let (pool, _g) = world().await;
    let id = id_of(put(&pool, &frame("t1", FrameKind::Start, false, false)).await);
    {
        let mut conn = pool.acquire().await.unwrap().detach();
        assert!(claim(&mut conn, id, Uuid::new_v4())
            .await
            .unwrap()
            .is_some());
        drop(conn);
    }
    assert!(unsent_for_instance(&pool, "c1", 10)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn waiting_non_redeliver_rows_are_capped_at_256_and_the_oldest_expire() {
    let (pool, _g) = world().await;
    let over = MAX_WAITING_PER_INSTANCE + 3;
    let mut ids = Vec::new();
    for i in 0..over {
        let turn = format!("t{i}");
        ids.push(id_of(
            put(&pool, &frame(&turn, FrameKind::Start, false, false)).await,
        ));
    }
    let rows = unsent_for_instance(&pool, "c1", 1000).await.unwrap();
    assert_eq!(rows.len() as i64, MAX_WAITING_PER_INSTANCE);
    assert_eq!(rows[0].id, ids[3]);
    assert_eq!(
        count(&pool, "state = 'expired' AND end_frame IS NULL").await,
        3
    );
}

#[tokio::test]
async fn redeliver_rows_are_not_capped() {
    let (pool, _g) = world().await;
    for i in 0..(MAX_WAITING_PER_INSTANCE + 5) {
        let turn = format!("t{i}");
        id_of(put(&pool, &frame(&turn, FrameKind::End, true, false)).await);
    }
    assert_eq!(
        count(&pool, "state = 'pending'").await,
        MAX_WAITING_PER_INSTANCE + 5
    );
}

#[tokio::test]
async fn ack_keep_leaves_a_tombstone_so_a_second_end_is_existing() {
    let (pool, _g) = world().await;
    id_of(put(&pool, &frame("t1", FrameKind::End, true, false)).await);
    assert!(ack_keep(&pool, "c1", "t1").await.unwrap());
    assert!(!ack_keep(&pool, "c1", "t1").await.unwrap());
    assert_eq!(
        put(&pool, &frame("t1", FrameKind::End, true, false)).await,
        Enqueued::Existing
    );
    let (state, nulled): (String, bool) = sqlx::query_as(
        "SELECT state, end_frame IS NULL FROM channel_outbound WHERE turn_id = 't1'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((state.as_str(), nulled), ("sent", true));
}

#[tokio::test]
async fn the_single_mode_ack_still_deletes_the_row() {
    let (pool, _g) = world().await;
    assert_eq!(
        enqueue(&pool, "c1", "t1", REF, b"frame").await.unwrap(),
        EnqueueOutcome::Stored
    );
    assert_eq!(
        enqueue(&pool, "c1", "t1", REF, b"again").await.unwrap(),
        EnqueueOutcome::Stored
    );
    assert!(mark_sent_by_turn(&pool, "c1", "t1").await.unwrap());
    assert!(ack(&pool, "c1", "t1").await.unwrap());
    assert_eq!(count(&pool, "true").await, 0);
    assert!(!exists_for_turn(&pool, "c1", "t1").await.unwrap());
}

#[tokio::test]
async fn existing_acks_path_functions_ignore_non_end_rows() {
    let (pool, _g) = world().await;
    for kind in [
        FrameKind::Start,
        FrameKind::ApprovalRequest,
        FrameKind::ApprovalResolved,
        FrameKind::Redact,
    ] {
        id_of(put(&pool, &frame("t1", kind, kind == FrameKind::Redact, false)).await);
    }
    let now = chrono::Utc::now() + Dur::hours(2);
    assert!(!exists_for_turn(&pool, "c1", "t1").await.unwrap());
    assert!(pending_for_instance(&pool, "c1", 10)
        .await
        .unwrap()
        .is_empty());
    assert!(due_resends(&pool, now, 10).await.unwrap().is_empty());
    assert!(!mark_sent_by_turn(&pool, "c1", "t1").await.unwrap());
    assert!(!ack(&pool, "c1", "t1").await.unwrap());
    assert!(!ack_keep(&pool, "c1", "t1").await.unwrap());
    assert_eq!(expire_instance(&pool, "c1").await.unwrap(), 0);
    let b = backlog(&pool).await.unwrap();
    assert_eq!((b.pending, b.gave_up), (0, Some(0)));
    assert_eq!(count(&pool, "state = 'pending'").await, 4);
    // A non-redeliver End row is not a resend candidate either.
    id_of(put(&pool, &frame("t2", FrameKind::End, false, false)).await);
    assert!(due_resends(&pool, now, 10).await.unwrap().is_empty());
}

#[tokio::test]
async fn expire_older_than_expires_unsent_rows_of_every_kind() {
    let (pool, _g) = world().await;
    for (i, kind) in [FrameKind::Start, FrameKind::End, FrameKind::ApprovalRequest]
        .into_iter()
        .enumerate()
    {
        let t = format!("t{i}");
        id_of(put(&pool, &frame(&t, kind, kind == FrameKind::End, false)).await);
    }
    sqlx::query("UPDATE channel_outbound SET enqueued_at = now() - interval '2 hours'")
        .execute(&pool)
        .await
        .unwrap();
    let gone = expire_older_than(&pool, Dur::hours(1)).await.unwrap();
    assert_eq!(gone.len(), 3);
    assert_eq!(
        count(&pool, "state = 'expired' AND end_frame IS NULL").await,
        3
    );
}
