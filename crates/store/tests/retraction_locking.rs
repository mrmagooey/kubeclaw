//! Lock order of the retraction/persist paths (docs/specs/2026-10-30-v2-conversation-context.md section 8):
//! advisory(conversation_messages:...) -> conversation row -> task_group -> task -> message -> conversation_summary -> blob rows.
//! Every wait is bounded; a deadlock shows up as 40P01 or a timeout, never a silent pass.
use kubeclaw_store::conversation::{
    append_user_row, conversation_messages_lock_key, insert_summary_if_newer, load_or_create_conversation, retract_message,
    ConversationId, NewUserRow, RetractOutcome,
};
use kubeclaw_test_support::fixtures::insert_channel;
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;
use std::time::Duration;
use tokio::time::{sleep, timeout};

async fn world() -> (PgPool, kubeclaw_test_support::Guard, ConversationId) {
    let (pool, g) = kubeclaw_test_support::fresh_db_with(PgPoolOptions::new().max_connections(8)).await;
    insert_channel(&pool, "chan", "none").await;
    let conv = load_or_create_conversation(&pool, "chan", "ref-1").await.unwrap();
    (pool, g, conv)
}

async fn persist(pool: &PgPool, conv: ConversationId, text: &str, nid: Option<&str>) -> anyhow::Result<i64> {
    append_user_row(
        pool,
        NewUserRow {
            conversation: conv,
            instance: "chan",
            conversation_ref: "ref-1",
            content: &serde_json::json!(text),
            attachment_shas: &[],
            native_identity: None,
            anonymous_inbound: false,
            sender_principal: None,
            native_message_id: nid,
            retained: &[],
        },
    )
    .await
}

async fn user_row(pool: &PgPool, conv: ConversationId, text: &str, nid: &str) -> i64 {
    sqlx::query_scalar(
        "INSERT INTO message (conversation_id, role, content, native_message_id) VALUES ($1, 'user', $2, $3) RETURNING id",
    )
    .bind(conv.0)
    .bind(serde_json::json!(text))
    .bind(nid)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// Polls (20 ms, 10 s bound) until at least `n` other backends are waiting on a lock, so an `is_finished` assertion that follows
/// is made while the task is really blocked and not merely slow. Panics when the bound passes.
async fn wait_blocked(pool: &PgPool, n: i64) {
    for _ in 0..500 {
        let blocked: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity WHERE wait_event_type = 'Lock' AND pid <> pg_backend_pid() AND datname = current_database()",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        if blocked >= n {
            return;
        }
        sleep(Duration::from_millis(20)).await;
    }
    panic!("fewer than {n} backends ever blocked on a lock");
}

fn sqlstate(e: &sqlx::Error) -> Option<String> {
    e.as_database_error().and_then(|d| d.code()).map(|c| c.to_string())
}

#[test]
fn the_advisory_key_separates_instance_and_ref_unambiguously() {
    assert_eq!(conversation_messages_lock_key("chan", "ref-1"), "conversation_messages:4:chan:ref-1");
    assert_ne!(conversation_messages_lock_key("a", "b:c"), conversation_messages_lock_key("a:b", "c"));
    assert_ne!(conversation_messages_lock_key("chan", "ref-1"), conversation_messages_lock_key("chan", "ref-2"));
}

/// Both paths take the SAME key, and only for the same (instance, ref); a persist without an id takes none.
#[tokio::test]
async fn retract_and_persist_share_one_advisory_key_and_other_refs_do_not() {
    let (pool, _g, conv) = world().await;
    let mut holder = pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(conversation_messages_lock_key("chan", "ref-1"))
        .execute(&mut *holder)
        .await
        .unwrap();
    // positive controls while the key is held: an id-less persist and another ref's retraction are not blocked
    timeout(Duration::from_secs(5), persist(&pool, conv, "no id, no lock", None)).await.expect("an id-less persist takes no advisory lock").unwrap();
    let other = timeout(Duration::from_secs(5), retract_message(&pool, "chan", "ref-2", "x")).await.expect("another ref has another key").unwrap();
    assert_eq!(other, RetractOutcome::Pending);
    // the two that must wait
    let (p1, p2) = (pool.clone(), pool.clone());
    let retract = tokio::spawn(async move { retract_message(&p1, "chan", "ref-1", "n1").await });
    let append = tokio::spawn(async move { persist(&p2, conv, "with id", Some("n2")).await });
    wait_blocked(&pool, 2).await;
    assert!(!retract.is_finished(), "retract_message waits for the key");
    assert!(!append.is_finished(), "an append with a native id waits for the key");
    holder.commit().await.unwrap();
    timeout(Duration::from_secs(10), async {
        retract.await.unwrap().unwrap();
        append.await.unwrap().unwrap();
    })
    .await
    .expect("both finish once the key is released");
}

/// The two interleavings of a retraction and the persist of the message it retracts, on one key: whichever wins, the stored
/// content is gone and no pending row is left behind. Many rounds so both orders occur.
#[tokio::test]
async fn concurrent_retract_and_persist_never_leave_the_content_stored() {
    let (pool, _g, conv) = world().await;
    for i in 0..30 {
        let nid = format!("n{i}");
        let text = format!("secret {i}");
        let (p1, p2, n1, n2) = (pool.clone(), pool.clone(), nid.clone(), nid.clone());
        let retract = tokio::spawn(async move { retract_message(&p1, "chan", "ref-1", &n1).await });
        let append = tokio::spawn(async move { persist(&p2, conv, &text, Some(&n2)).await });
        let (r, a) = timeout(Duration::from_secs(20), async { (retract.await, append.await) })
            .await
            .expect("no deadlock and no hang");
        r.unwrap().unwrap();
        let id = a.unwrap().unwrap();
        let (content, retracted): (serde_json::Value, bool) =
            sqlx::query_as("SELECT content, retracted_at IS NOT NULL FROM message WHERE id = $1").bind(id).fetch_one(&pool).await.unwrap();
        assert_eq!((content, retracted), (serde_json::json!(""), true), "round {i}: the content must not survive");
        let pending: i64 = sqlx::query_scalar("SELECT count(*) FROM pending_retraction WHERE native_message_id = $1").bind(&nid).fetch_one(&pool).await.unwrap();
        assert_eq!(pending, 0, "round {i}: no pending row outlives its match");
    }
}

/// CONTROL for the next test: the order the spec forbids (insert the row and lock the blob BEFORE the conversation FOR UPDATE)
/// really deadlocks against a conversation FOR SHARE holder that then wants the same blob, which is exactly what
/// `inject_result` / `inject_group_results` do through `bind_attachments`. If this stops failing, the test below proves nothing.
#[tokio::test]
async fn the_wrong_order_really_deadlocks_so_the_test_below_can_fail() {
    let (pool, _g, conv) = world().await;
    let s = "d".repeat(64);
    kubeclaw_store::attachment::insert_blob(&pool, "chan", &s, "image/png", 3, b"abc").await.unwrap();
    let mut a = pool.begin().await.unwrap();
    let mut b = pool.begin().await.unwrap();
    // A (the wrong-order persist): insert the row (KEY SHARE on the conversation), lock the blob
    sqlx::query("INSERT INTO message (conversation_id, role, content) VALUES ($1, 'user', '\"x\"'::jsonb)").bind(conv.0).execute(&mut *a).await.unwrap();
    sqlx::query("SELECT sha256 FROM blob WHERE channel_instance_id = 'chan' AND sha256 = $1 FOR UPDATE").bind(&s).fetch_all(&mut *a).await.unwrap();
    // B (an injection): the conversation FOR SHARE, then the same blob (blocks on A)
    sqlx::query("SELECT 1 FROM conversation WHERE id = $1 FOR SHARE").bind(conv.0).fetch_one(&mut *b).await.unwrap();
    let s2 = s.clone();
    let tb = tokio::spawn(async move {
        let r = sqlx::query("SELECT sha256 FROM blob WHERE channel_instance_id = 'chan' AND sha256 = $1 FOR UPDATE").bind(&s2).fetch_all(&mut *b).await;
        (b, r)
    });
    wait_blocked(&pool, 1).await;
    // A now wants the conversation FOR UPDATE: it waits on B's FOR SHARE, B waits on A's blob: a cycle
    let ra = timeout(Duration::from_secs(20), sqlx::query("SELECT 1 FROM conversation WHERE id = $1 FOR UPDATE").bind(conv.0).fetch_one(&mut *a))
        .await
        .expect("the deadlock detector must fire within the bound");
    let (_b, rb) = timeout(Duration::from_secs(20), tb).await.expect("B must be released").unwrap();
    let codes = [ra.err().and_then(|e| sqlstate(&e)), rb.err().and_then(|e| sqlstate(&e))];
    assert!(codes.iter().any(|c| c.as_deref() == Some("40P01")), "one side must have been chosen as the deadlock victim: {codes:?}");
}

/// The real thing: a matched-pending persist (advisory, consume, conversation FOR UPDATE, THEN insert and blob) against a FOR SHARE
/// holder that wants the shared blob. B must get the blob lock while A waits for the conversation, because A holds no blob yet.
#[tokio::test]
async fn persist_matching_pending_vs_a_share_locker_on_a_shared_blob_does_not_deadlock() {
    let (pool, _g, conv) = world().await;
    let s = "e".repeat(64);
    kubeclaw_store::attachment::insert_blob(&pool, "chan", &s, "image/png", 3, b"abc").await.unwrap();
    assert_eq!(retract_message(&pool, "chan", "ref-1", "n1").await.unwrap(), RetractOutcome::Pending);
    // B: the injection's first two statements (task.rs / task_group.rs: conversation FOR SHARE, later the blob via bind_attachments)
    let mut b = pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM conversation WHERE id = $1 FOR SHARE").bind(conv.0).fetch_one(&mut *b).await.unwrap();
    // A: the real persist, with the shared blob attached
    let p = pool.clone();
    let content = serde_json::json!([{"type": "text", "text": "see"}, {"type": "kubeclaw_attachment", "sha256": s, "mime": "image/png", "size": 3}]);
    let shas = vec![s.clone()];
    let retained = vec![kubeclaw_store::attachment::RetainedText {
        ord: 0,
        parts: vec![kubeclaw_store::attachment::RetainedPart { by: "ex".into(), text: "populated, then tombstoned".into() }],
    }];
    let a = tokio::spawn(async move {
        append_user_row(
            &p,
            NewUserRow {
                conversation: conv,
                instance: "chan",
                conversation_ref: "ref-1",
                content: &content,
                attachment_shas: &shas,
                native_identity: None,
                anonymous_inbound: false,
                sender_principal: None,
                native_message_id: Some("n1"),
                retained: &retained,
            },
        )
        .await
    });
    wait_blocked(&pool, 1).await;
    assert!(!a.is_finished(), "A consumed the pending row and now waits for the conversation FOR UPDATE behind B's FOR SHARE");
    // The discriminating assertion: B takes the blob lock at once. Under the wrong order A would already hold it.
    timeout(
        Duration::from_secs(3),
        sqlx::query("SELECT sha256 FROM blob WHERE channel_instance_id = 'chan' AND sha256 = $1 FOR UPDATE").bind(&s).fetch_all(&mut *b),
    )
    .await
    .expect("B must get the blob: the persist holds no blob lock while it waits for the conversation")
    .unwrap();
    b.commit().await.unwrap();
    let id = timeout(Duration::from_secs(10), a).await.expect("A finishes once B commits").unwrap().unwrap();
    let (retracted, bindings): (bool, i64) = sqlx::query_as(
        "SELECT retracted_at IS NOT NULL, (SELECT count(*) FROM message_attachment WHERE message_id = $1) FROM message WHERE id = $1",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(retracted && bindings == 0, "stored already tombstoned, bindings gone");
}

/// A summary insert and a retraction of a row it covers, concurrently: whichever order, no summary that covers a retracted row
/// survives (insert first: the retraction deletes it; retraction first: the epoch moved, so the insert is discarded).
#[tokio::test]
async fn concurrent_summary_insert_and_retraction_never_leave_a_covering_summary() {
    let (pool, _g, _conv) = world().await;
    let mut discarded = 0;
    let mut deleted = 0;
    for i in 0..30 {
        let conv = load_or_create_conversation(&pool, "chan", &format!("round-{i}")).await.unwrap();
        let rows: Vec<i64> = {
            let mut v = Vec::new();
            for k in 0..4 {
                v.push(user_row(&pool, conv, &format!("row {k}"), &format!("r{i}-{k}")).await);
            }
            v
        };
        let (p1, p2) = (pool.clone(), pool.clone());
        let covers = rows[2];
        let nid = format!("r{i}-1");
        let insert = tokio::spawn(async move { insert_summary_if_newer(&p1, conv, "S", covers, 1, &[], 0, None).await });
        let retract = tokio::spawn(async move { retract_message(&p2, "chan", &format!("round-{i}"), &nid).await });
        let (ins, ret) = timeout(Duration::from_secs(20), async { (insert.await, retract.await) }).await.expect("no deadlock, no hang");
        let landed = ins.unwrap().unwrap();
        let out = ret.unwrap().unwrap();
        match (landed, &out) {
            (false, _) => discarded += 1,
            (true, RetractOutcome::Tombstoned { summaries_deleted, .. }) => {
                assert_eq!(*summaries_deleted, 1, "round {i}: the insert landed first, so the tombstone must have deleted it");
                deleted += 1;
            }
            other => panic!("round {i}: unexpected {other:?}"),
        }
        let covering: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM conversation_summary s JOIN message m \
               ON m.conversation_id = s.conversation_id AND m.id <= s.covers_through_message_id \
             WHERE s.conversation_id = $1 AND m.retracted_at IS NOT NULL",
        )
        .bind(conv.0)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(covering, 0, "round {i}: a summary covering a retracted row survived");
    }
    eprintln!("summary/retraction interleavings: insert discarded {discarded}, insert deleted {deleted}");
}

/// Deterministic half: a retraction that queues behind an in-flight summary insert (same conversation row lock) deletes the
/// summary that insert committed.
#[tokio::test]
async fn a_retraction_queued_behind_a_summary_insert_deletes_the_summary_it_committed() {
    let (pool, _g, conv) = world().await;
    let r: Vec<i64> = {
        let mut v = Vec::new();
        for k in 1..=4 {
            v.push(user_row(&pool, conv, &format!("row {k}"), &format!("n{k}")).await);
        }
        v
    };
    let mut insert_tx = pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM conversation WHERE id = $1 FOR UPDATE").bind(conv.0).fetch_one(&mut *insert_tx).await.unwrap();
    let p = pool.clone();
    let retract = tokio::spawn(async move { retract_message(&p, "chan", "ref-1", "n2").await });
    wait_blocked(&pool, 1).await;
    assert!(!retract.is_finished(), "the retraction found its row and waits for the conversation row");
    sqlx::query(
        "INSERT INTO conversation_summary (conversation_id, content, covers_through_message_id, inserted_after_message_id, trigger_estimate_tokens) \
         VALUES ($1, 'S', $2, $3, 1)",
    )
    .bind(conv.0)
    .bind(r[2])
    .bind(r[3])
    .execute(&mut *insert_tx)
    .await
    .unwrap();
    insert_tx.commit().await.unwrap();
    let out = timeout(Duration::from_secs(10), retract).await.expect("no hang").unwrap().unwrap();
    assert!(matches!(out, RetractOutcome::Tombstoned { summaries_deleted: 1, .. }), "{out:?}");
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM conversation_summary").fetch_one(&pool).await.unwrap();
    assert_eq!(left, 0);
}

/// The epoch bump happens under the conversation row lock, never before it: a holder that only conflicts with `FOR UPDATE`
/// (`FOR KEY SHARE`; a plain `UPDATE` would queue behind `FOR UPDATE` too and hide an early bump) keeps the retraction waiting
/// for the row, and during that wait the committed epoch must not have moved.
#[tokio::test]
async fn a_retraction_bumps_the_epoch_only_under_the_conversation_row_lock() {
    let (pool, _g, conv) = world().await;
    user_row(&pool, conv, "row", "n1").await;
    let epoch = |pool: PgPool| async move {
        sqlx::query_scalar::<_, i32>("SELECT retraction_epoch FROM conversation WHERE id = $1").bind(conv.0).fetch_one(&pool).await.unwrap()
    };
    let before = epoch(pool.clone()).await;
    let mut holder = pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM conversation WHERE id = $1 FOR KEY SHARE").bind(conv.0).fetch_one(&mut *holder).await.unwrap();
    let p = pool.clone();
    let retract = tokio::spawn(async move { retract_message(&p, "chan", "ref-1", "n1").await });
    wait_blocked(&pool, 1).await;
    assert!(!retract.is_finished(), "the retraction waits for the conversation row");
    assert_eq!(epoch(pool.clone()).await, before, "the epoch must not move while the retraction waits for the row lock");
    holder.commit().await.unwrap();
    let out = timeout(Duration::from_secs(10), retract).await.expect("no hang").unwrap().unwrap();
    assert!(matches!(out, RetractOutcome::Tombstoned { .. }), "{out:?}");
    assert_eq!(epoch(pool.clone()).await, before + 1, "exactly one bump");
}
