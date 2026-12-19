//! #155: the durable channel-delivery queue (`kubeclaw_store::channel_outbound`), the `channel_instance.acks` flag and
//! migration 0049.

use chrono::{Duration, Utc};
use kubeclaw_store::channel_outbound::{
    ack, due_resends, enqueue, expire_instance, expire_older_than, fail, mark_sent,
    pending_for_instance, prune_done_older_than, EnqueueOutcome,
};
use kubeclaw_store::conversation::{erase, load_or_create_conversation};
use kubeclaw_store::registry::{load_acks_flags, set_acks};
use kubeclaw_test_support::fixtures::insert_channel;
use sqlx::PgPool;

const REF: &str = "room-1";

async fn setup() -> (PgPool, kubeclaw_test_support::Guard) {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    for i in ["chan-a", "chan-b"] {
        insert_channel(&pool, i, "none").await;
        load_or_create_conversation(&pool, i, REF).await.unwrap();
    }
    (pool, g)
}

async fn state_of(pool: &PgPool, instance: &str, turn: &str) -> Option<(String, bool, bool)> {
    sqlx::query_as(
        "SELECT state, end_frame IS NULL, done_at IS NOT NULL FROM channel_outbound \
         WHERE channel_instance_id = $1 AND turn_id = $2",
    )
    .bind(instance)
    .bind(turn)
    .fetch_optional(pool)
    .await
    .unwrap()
}

async fn put(pool: &PgPool, instance: &str, turn: &str) -> EnqueueOutcome {
    enqueue(pool, instance, turn, REF, turn.as_bytes())
        .await
        .unwrap()
}

#[tokio::test]
async fn enqueue_is_idempotent_and_keeps_the_first_frame() {
    let (pool, _g) = setup().await;
    assert_eq!(
        enqueue(&pool, "chan-a", "t1", REF, b"first").await.unwrap(),
        EnqueueOutcome::Stored
    );
    assert_eq!(
        enqueue(&pool, "chan-a", "t1", REF, b"second")
            .await
            .unwrap(),
        EnqueueOutcome::Stored
    );
    let rows = pending_for_instance(&pool, "chan-a", 10).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].end_frame, b"first");
    assert_eq!(
        (rows[0].turn_id.as_str(), rows[0].conversation_ref.as_str()),
        ("t1", REF)
    );
    assert_eq!(rows[0].attempts, 0);
}

#[tokio::test]
async fn enqueue_reports_no_conversation_for_a_missing_and_an_erased_conversation() {
    let (pool, _g) = setup().await;
    assert_eq!(
        enqueue(&pool, "chan-a", "t1", "never-created", b"x")
            .await
            .unwrap(),
        EnqueueOutcome::NoConversation
    );
    assert_eq!(put(&pool, "chan-a", "t2").await, EnqueueOutcome::Stored);
    erase(&pool, "chan-a", REF).await.unwrap().expect("existed");
    // Erase removed the queued end with the conversation, and a late turn cannot re-store its reply.
    assert!(state_of(&pool, "chan-a", "t2").await.is_none());
    assert_eq!(
        put(&pool, "chan-a", "t3").await,
        EnqueueOutcome::NoConversation
    );
    assert!(state_of(&pool, "chan-a", "t3").await.is_none());
    // The other instance's conversation with the same ref is untouched.
    assert_eq!(put(&pool, "chan-b", "t4").await, EnqueueOutcome::Stored);
}

#[tokio::test]
async fn pending_for_instance_is_ordered_by_id_scoped_and_limited() {
    let (pool, _g) = setup().await;
    for t in ["t3", "t1", "t2"] {
        put(&pool, "chan-a", t).await;
    }
    put(&pool, "chan-b", "tb").await;
    let turns: Vec<_> = pending_for_instance(&pool, "chan-a", 10)
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.turn_id)
        .collect();
    assert_eq!(turns, ["t3", "t1", "t2"]);
    assert_eq!(
        pending_for_instance(&pool, "chan-a", 2)
            .await
            .unwrap()
            .len(),
        2
    );
}

#[tokio::test]
async fn ack_deletes_only_the_same_instances_pending_row() {
    let (pool, _g) = setup().await;
    put(&pool, "chan-a", "t1").await;
    put(&pool, "chan-b", "t1").await;
    assert!(ack(&pool, "chan-b", "t1").await.unwrap());
    assert!(state_of(&pool, "chan-b", "t1").await.is_none());
    assert!(
        state_of(&pool, "chan-a", "t1").await.is_some(),
        "other instance untouched"
    );
    assert!(
        !ack(&pool, "chan-b", "t1").await.unwrap(),
        "repeat is a no-op"
    );
    assert!(!ack(&pool, "chan-a", "unknown").await.unwrap());
}

#[tokio::test]
async fn fail_stores_capped_values_nulls_the_frame_and_is_a_noop_when_not_pending() {
    let (pool, _g) = setup().await;
    put(&pool, "chan-a", "t1").await;
    // Another instance's failure for the same turn id touches nothing.
    assert!(!fail(&pool, "chan-b", "t1", "c", "m").await.unwrap());
    assert_eq!(state_of(&pool, "chan-a", "t1").await.unwrap().0, "pending");
    let code = "c".repeat(100);
    let msg = "é".repeat(600); // multibyte: a byte cut would split a char
    assert!(fail(&pool, "chan-a", "t1", &code, &msg).await.unwrap());
    assert_eq!(
        state_of(&pool, "chan-a", "t1").await,
        Some(("failed".into(), true, true))
    );
    let (c, m): (String, String) = sqlx::query_as(
        "SELECT failure_code, failure_message FROM channel_outbound WHERE turn_id = 't1'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(c.chars().count(), 64);
    assert_eq!(m.chars().count(), 512);
    // Not pending any more: ack and a second fail are no-ops and the row stays failed.
    assert!(!ack(&pool, "chan-a", "t1").await.unwrap());
    assert!(!fail(&pool, "chan-a", "t1", "other", "other").await.unwrap());
    assert_eq!(state_of(&pool, "chan-a", "t1").await.unwrap().0, "failed");
    assert!(pending_for_instance(&pool, "chan-a", 10)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn due_resends_picks_a_never_sent_row_and_mark_sent_backs_it_off() {
    let (pool, _g) = setup().await;
    put(&pool, "chan-a", "t1").await;
    let due = due_resends(&pool, Utc::now() + Duration::seconds(1), 10)
        .await
        .unwrap();
    assert_eq!(due.len(), 1, "next_resend_at defaults to the insert time");
    assert!(mark_sent(&pool, due[0].id).await.unwrap());
    let now = Utc::now();
    assert!(due_resends(&pool, now + Duration::seconds(1), 10)
        .await
        .unwrap()
        .is_empty());
    assert!(due_resends(&pool, now + Duration::seconds(29), 10)
        .await
        .unwrap()
        .is_empty());
    let later = due_resends(&pool, now + Duration::seconds(31), 10)
        .await
        .unwrap();
    assert_eq!((later.len(), later[0].attempts), (1, 1));
    // attempts 1 -> 60 s backoff.
    assert!(mark_sent(&pool, later[0].id).await.unwrap());
    let now = Utc::now();
    assert!(due_resends(&pool, now + Duration::seconds(55), 10)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        due_resends(&pool, now + Duration::seconds(65), 10)
            .await
            .unwrap()
            .len(),
        1
    );
    // The backoff is capped at one hour.
    sqlx::query("UPDATE channel_outbound SET attempts = 40")
        .execute(&pool)
        .await
        .unwrap();
    mark_sent(&pool, later[0].id).await.unwrap();
    let now = Utc::now();
    assert!(due_resends(&pool, now + Duration::seconds(3590), 10)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        due_resends(&pool, now + Duration::seconds(3605), 10)
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn mark_sent_and_due_resends_ignore_rows_that_are_not_pending() {
    let (pool, _g) = setup().await;
    put(&pool, "chan-a", "t1").await;
    let id = pending_for_instance(&pool, "chan-a", 1).await.unwrap()[0].id;
    fail(&pool, "chan-a", "t1", "x", "y").await.unwrap();
    assert!(!mark_sent(&pool, id).await.unwrap());
    assert!(due_resends(&pool, Utc::now() + Duration::days(1), 10)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn expire_instance_expires_only_that_instances_pending_rows() {
    let (pool, _g) = setup().await;
    put(&pool, "chan-a", "t1").await;
    put(&pool, "chan-a", "t2").await;
    put(&pool, "chan-b", "t3").await;
    fail(&pool, "chan-a", "t2", "x", "y").await.unwrap();
    assert_eq!(expire_instance(&pool, "chan-a").await.unwrap(), 1);
    assert_eq!(
        state_of(&pool, "chan-a", "t1").await,
        Some(("expired".into(), true, true))
    );
    assert_eq!(state_of(&pool, "chan-a", "t2").await.unwrap().0, "failed");
    assert_eq!(state_of(&pool, "chan-b", "t3").await.unwrap().0, "pending");
}

#[tokio::test]
async fn expire_older_than_and_prune_done_older_than_use_their_ages() {
    let (pool, _g) = setup().await;
    put(&pool, "chan-a", "old").await;
    put(&pool, "chan-a", "new").await;
    sqlx::query(
        "UPDATE channel_outbound SET enqueued_at = now() - interval '8 days' WHERE turn_id = 'old'",
    )
    .execute(&pool)
    .await
    .unwrap();
    let expired = expire_older_than(&pool, Duration::days(7)).await.unwrap();
    assert_eq!(
        expired,
        [("chan-a".to_string(), "old".to_string(), "end".to_string())]
    );
    assert_eq!(
        state_of(&pool, "chan-a", "old").await,
        Some(("expired".into(), true, true))
    );
    assert_eq!(state_of(&pool, "chan-a", "new").await.unwrap().0, "pending");

    // Fresh done rows survive a 7-day prune; aged ones go; pending rows are never pruned.
    assert_eq!(
        prune_done_older_than(&pool, Duration::days(7))
            .await
            .unwrap(),
        0
    );
    sqlx::query(
        "UPDATE channel_outbound SET done_at = now() - interval '8 days' WHERE turn_id = 'old'",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(
        prune_done_older_than(&pool, Duration::days(7))
            .await
            .unwrap(),
        1
    );
    assert!(state_of(&pool, "chan-a", "old").await.is_none());
    assert!(state_of(&pool, "chan-a", "new").await.is_some());
}

#[tokio::test]
async fn the_acks_flag_defaults_false_is_settable_and_loadable_for_all_instances() {
    let (pool, _g) = setup().await;
    let flags = |v: Vec<(String, bool)>| {
        let mut v = v;
        v.sort();
        v
    };
    assert_eq!(
        flags(load_acks_flags(&pool).await.unwrap()),
        [("chan-a".to_string(), false), ("chan-b".to_string(), false)]
    );
    assert!(set_acks(&pool, "chan-a", true).await.unwrap());
    assert!(!set_acks(&pool, "missing", true).await.unwrap());
    assert_eq!(
        flags(load_acks_flags(&pool).await.unwrap()),
        [("chan-a".to_string(), true), ("chan-b".to_string(), false)]
    );
    assert!(set_acks(&pool, "chan-a", false).await.unwrap());
    assert!(!load_acks_flags(&pool)
        .await
        .unwrap()
        .iter()
        .any(|(_, a)| *a));
}

#[tokio::test]
async fn rows_cascade_with_their_channel_instance() {
    let (pool, _g) = setup().await;
    put(&pool, "chan-a", "t1").await;
    kubeclaw_store::registry::delete_channel_instance(&pool, "chan-a")
        .await
        .unwrap();
    assert!(state_of(&pool, "chan-a", "t1").await.is_none());
}

#[tokio::test]
async fn fail_strips_nul_and_control_characters_before_storing() {
    let (pool, _g) = setup().await;
    put(&pool, "chan-a", "t1").await;
    assert!(fail(&pool, "chan-a", "t1", "co\0de\n", "mess\0age\x07 ok")
        .await
        .unwrap());
    let (c, m): (String, String) = sqlx::query_as(
        "SELECT failure_code, failure_message FROM channel_outbound WHERE turn_id = 't1'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((c.as_str(), m.as_str()), ("code", "message ok"));
}

#[tokio::test]
async fn due_resends_orders_by_instance_then_id() {
    let (pool, _g) = setup().await;
    for (i, t) in [
        ("chan-b", "b1"),
        ("chan-a", "a1"),
        ("chan-b", "b2"),
        ("chan-a", "a2"),
    ] {
        put(&pool, i, t).await;
    }
    let got: Vec<_> = due_resends(&pool, Utc::now() + Duration::seconds(1), 10)
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.turn_id)
        .collect();
    assert_eq!(got, ["a1", "a2", "b1", "b2"]);
}

#[tokio::test]
async fn enqueue_blocks_behind_an_in_flight_erase_then_reports_no_conversation() {
    let (pool, _g) = setup().await;
    // An erase transaction past its conversation FOR UPDATE, not yet committed.
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM conversation WHERE channel_instance_id = 'chan-a' AND conversation_ref = $1 FOR UPDATE")
        .bind(REF)
        .execute(&mut *tx)
        .await
        .unwrap();
    let p = pool.clone();
    let mut h = tokio::spawn(async move { put(&p, "chan-a", "late").await });
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(500), &mut h)
            .await
            .is_err(),
        "enqueue must wait for the erase"
    );
    sqlx::query("DELETE FROM channel_outbound WHERE channel_instance_id = 'chan-a'")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query(
        "DELETE FROM conversation WHERE channel_instance_id = 'chan-a' AND conversation_ref = $1",
    )
    .bind(REF)
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(h.await.unwrap(), EnqueueOutcome::NoConversation);
    assert!(state_of(&pool, "chan-a", "late").await.is_none());
}

#[tokio::test]
async fn mark_sent_by_turn_advances_attempts_and_backoff_and_is_a_noop_once_acked() {
    let (pool, _g) = setup().await;
    put(&pool, "chan-a", "t1").await;
    put(&pool, "chan-b", "t1").await;
    assert!(
        kubeclaw_store::channel_outbound::mark_sent_by_turn(&pool, "chan-a", "t1")
            .await
            .unwrap()
    );
    let rows = pending_for_instance(&pool, "chan-a", 10).await.unwrap();
    assert_eq!(rows[0].attempts, 1);
    assert!(
        due_resends(&pool, Utc::now(), 10)
            .await
            .unwrap()
            .iter()
            .all(|r| r.channel_instance_id != "chan-a"),
        "no longer due: the backoff is in the future"
    );
    assert_eq!(
        pending_for_instance(&pool, "chan-b", 10).await.unwrap()[0].attempts,
        0,
        "another instance's row with the same turn id is untouched"
    );
    assert!(ack(&pool, "chan-a", "t1").await.unwrap());
    assert!(
        !kubeclaw_store::channel_outbound::mark_sent_by_turn(&pool, "chan-a", "t1")
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn set_acks_returning_previous_reports_the_old_value_in_the_same_statement() {
    let (pool, _g) = setup().await;
    use kubeclaw_store::registry::set_acks_returning_previous as swap;
    assert_eq!(swap(&pool, "chan-a", true).await.unwrap(), Some(false));
    assert_eq!(swap(&pool, "chan-a", true).await.unwrap(), Some(true));
    assert_eq!(swap(&pool, "chan-a", false).await.unwrap(), Some(true));
    assert_eq!(swap(&pool, "missing", true).await.unwrap(), None);
    assert_eq!(
        load_acks_flags(&pool)
            .await
            .unwrap()
            .iter()
            .filter(|(_, a)| *a)
            .count(),
        0
    );
}

#[tokio::test]
async fn due_resends_for_only_returns_the_named_instances() {
    let (pool, _g) = setup().await;
    put(&pool, "chan-a", "t1").await;
    let now = Utc::now() + Duration::seconds(1);
    let none =
        kubeclaw_store::channel_outbound::due_resends_for(&pool, &["other".to_string()], now, 10)
            .await
            .unwrap();
    assert!(none.is_empty());
    let one =
        kubeclaw_store::channel_outbound::due_resends_for(&pool, &["chan-a".to_string()], now, 10)
            .await
            .unwrap();
    assert_eq!(one.len(), 1);
}

#[tokio::test]
async fn backlog_counts_pending_and_failed_rows() {
    let (pool, _g) = setup().await;
    let b = kubeclaw_store::channel_outbound::backlog(&pool).await.unwrap();
    assert_eq!((b.pending, b.oldest_age_secs, b.gave_up), (0, None, Some(0)));
    for t in ["t1", "t2", "t3"] {
        put(&pool, "chan-a", t).await;
    }
    let b = kubeclaw_store::channel_outbound::backlog(&pool).await.unwrap();
    assert_eq!((b.pending, b.gave_up), (3, Some(0)));
    assert!(b.oldest_age_secs.unwrap() >= 0.0);
    assert!(ack(&pool, "chan-a", "t1").await.unwrap());
    assert_eq!(kubeclaw_store::channel_outbound::backlog(&pool).await.unwrap().pending, 2);
    assert!(fail(&pool, "chan-a", "t2", "code", "msg").await.unwrap());
    let b = kubeclaw_store::channel_outbound::backlog(&pool).await.unwrap();
    assert_eq!((b.pending, b.gave_up), (1, Some(1)));
}
