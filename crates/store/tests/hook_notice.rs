//! Hook notices (docs/specs/2026-10-30-v2-hook-notices.md 4.3, 4.4, 4.7, 4.8): the table, enqueue with dedupe, the hourly rate limit
//! and the in-transaction audit, the worker's queries, and erasure.
use kubeclaw_store::conversation::{erase, erase_by_id, load_or_create_conversation};
use kubeclaw_store::hook_notice::{self as hn, Enqueued, NewNotice};
use kubeclaw_store::principal_erase::erase_principal_rows;
use kubeclaw_store::PrincipalId;
use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
use sqlx::PgPool;
use uuid::Uuid;

const TEXT: &str = "SECRET-NOTICE-TEXT";

async fn world() -> (PgPool, kubeclaw_test_support::Guard, Uuid) {
    let (pool, g) =
        kubeclaw_test_support::fresh_db_with(sqlx::postgres::PgPoolOptions::new().max_connections(8)).await;
    insert_channel(&pool, "c1", "none").await;
    let alice = insert_user(&pool, "alice", None, "active").await;
    (pool, g, alice)
}

fn notice(principal: Uuid, cap: &str, key: &str) -> NewNotice {
    NewNotice {
        principal,
        capability: cap.into(),
        hook: "kubeclaw/on_tool_result".into(),
        channel_instance: "c1".into(),
        conversation_ref: "room".into(),
        turn_ref: Some(Uuid::new_v4().to_string()),
        text: TEXT.into(),
        dedupe_key: key.into(),
    }
}

async fn count(pool: &PgPool, sql: &str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

#[tokio::test]
async fn migration_0060_creates_the_table_with_a_unique_dedupe_key() {
    let (pool, _g, alice) = world().await;
    let v: Option<i64> = sqlx::query_scalar("SELECT version FROM _sqlx_migrations WHERE version = 60")
        .fetch_optional(&pool)
        .await
        .unwrap();
    assert_eq!(v, Some(60), "0060 is applied");
    let ins = "INSERT INTO hook_notice (principal, capability, hook, channel_instance, conversation_ref, text, dedupe_key) \
               VALUES ($1, 'echo', 'kubeclaw/on_tool_result', 'c1', 'room', 't', 'k-1')";
    sqlx::query(ins).bind(alice).execute(&pool).await.unwrap();
    assert!(sqlx::query(ins).bind(alice).execute(&pool).await.is_err(), "dedupe_key is UNIQUE");
    let (unsent, has_id): (bool, bool) = sqlx::query_as("SELECT sent_at IS NULL, id IS NOT NULL FROM hook_notice")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(unsent && has_id);
}

#[tokio::test]
async fn a_queued_notice_writes_one_allow_audit_row_that_never_carries_the_text() {
    let (pool, _g, alice) = world().await;
    let n = notice(alice, "echo", "turn:t-1:kubeclaw/on_tool_result:echo");
    let out = hn::enqueue(&pool, std::slice::from_ref(&n)).await.unwrap();
    assert_eq!(out, vec![Enqueued::Queued]);
    let rows: Vec<(String, String, String, String, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT resource, verb, verdict, reason, turn_id, via FROM authz_audit WHERE resource LIKE 'notice:%'",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        rows,
        vec![(
            "notice:echo".into(),
            "invoke".into(),
            "allow".into(),
            "notice_queued".into(),
            n.turn_ref.clone(),
            Some("channel:c1".into())
        )]
    );
    assert_eq!(
        count(
            &pool,
            &format!("SELECT count(*) FROM authz_audit WHERE reason LIKE '%{TEXT}%' OR resource LIKE '%{TEXT}%' OR via LIKE '%{TEXT}%'")
        )
        .await,
        0,
        "the text is never audited"
    );
    let (text, hook, cap, turn): (String, String, String, Option<Uuid>) =
        sqlx::query_as("SELECT text, hook, capability, turn_id FROM hook_notice")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!((text.as_str(), hook.as_str(), cap.as_str()), (TEXT, "kubeclaw/on_tool_result", "echo"));
    assert_eq!(turn, Some(Uuid::parse_str(n.turn_ref.as_deref().unwrap()).unwrap()));
}

#[tokio::test]
async fn a_turn_ref_that_is_not_a_uuid_leaves_the_column_null_and_the_audit_keeps_the_raw_id() {
    let (pool, _g, alice) = world().await;
    let mut n = notice(alice, "echo", "turn:t-1:kubeclaw/on_tool_result:echo");
    n.turn_ref = Some("t-1".into());
    assert_eq!(hn::enqueue(&pool, &[n]).await.unwrap(), vec![Enqueued::Queued]);
    let turn: Option<Uuid> = sqlx::query_scalar("SELECT turn_id FROM hook_notice").fetch_one(&pool).await.unwrap();
    assert_eq!(turn, None);
    let audit: Option<String> =
        sqlx::query_scalar("SELECT turn_id FROM authz_audit WHERE resource = 'notice:echo'").fetch_one(&pool).await.unwrap();
    assert_eq!(audit.as_deref(), Some("t-1"));
}

#[tokio::test]
async fn a_repeated_dedupe_key_inserts_nothing_and_audits_nothing() {
    let (pool, _g, alice) = world().await;
    let n = notice(alice, "echo", "event:e-1:echo");
    assert_eq!(hn::enqueue(&pool, std::slice::from_ref(&n)).await.unwrap(), vec![Enqueued::Queued]);
    assert_eq!(hn::enqueue(&pool, std::slice::from_ref(&n)).await.unwrap(), vec![Enqueued::Duplicate]);
    assert_eq!(count(&pool, "SELECT count(*) FROM hook_notice").await, 1);
    assert_eq!(count(&pool, "SELECT count(*) FROM authz_audit WHERE resource LIKE 'notice:%'").await, 1, "one audit row, none for the skip");
}

#[tokio::test]
async fn the_twentieth_is_accepted_the_twenty_first_refused_and_a_duplicate_neither_counts_nor_audits() {
    let (pool, _g, alice) = world().await;
    let bob = insert_user(&pool, "bob", None, "active").await;
    for i in 0..20 {
        let out = hn::enqueue(&pool, &[notice(alice, "echo", &format!("k-{i}"))]).await.unwrap();
        assert_eq!(out, vec![Enqueued::Queued], "notice {i} is within the limit");
    }
    let out = hn::enqueue(&pool, &[notice(alice, "echo", "k-20")]).await.unwrap();
    assert_eq!(out, vec![Enqueued::RateLimited], "the 21st in the hour is refused");
    assert_eq!(count(&pool, "SELECT count(*) FROM hook_notice").await, 20, "nothing was inserted for the refused one");
    let deny: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT resource, verdict, reason FROM authz_audit WHERE resource LIKE 'notice:%' AND verdict = 'deny'",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(deny, vec![("notice:echo".into(), "deny".into(), "notice_rate_limited".into())]);
    assert_eq!(count(&pool, "SELECT count(*) FROM authz_audit WHERE verdict = 'allow' AND resource = 'notice:echo'").await, 20);
    // A skipped duplicate at the limit: no audit, no count.
    assert_eq!(hn::enqueue(&pool, &[notice(alice, "echo", "k-0")]).await.unwrap(), vec![Enqueued::Duplicate]);
    assert_eq!(count(&pool, "SELECT count(*) FROM authz_audit WHERE resource LIKE 'notice:%'").await, 21);
    // Another capability and another principal are unaffected.
    assert_eq!(hn::enqueue(&pool, &[notice(alice, "other", "o-1")]).await.unwrap(), vec![Enqueued::Queued]);
    assert_eq!(hn::enqueue(&pool, &[notice(bob, "echo", "b-1")]).await.unwrap(), vec![Enqueued::Queued]);
    // Rows older than an hour no longer count.
    sqlx::query("UPDATE hook_notice SET created_at = now() - interval '2 hours'").execute(&pool).await.unwrap();
    assert_eq!(hn::enqueue(&pool, &[notice(alice, "echo", "k-21")]).await.unwrap(), vec![Enqueued::Queued]);
}

#[tokio::test]
async fn concurrent_enqueues_cannot_exceed_the_limit() {
    let (pool, _g, alice) = world().await;
    let handles: Vec<_> = (0..30)
        .map(|i| {
            let pool = pool.clone();
            tokio::spawn(async move { hn::enqueue(&pool, &[notice(alice, "echo", &format!("c-{i}"))]).await.unwrap()[0] })
        })
        .collect();
    let mut queued = 0;
    let mut limited = 0;
    for h in handles {
        match h.await.unwrap() {
            Enqueued::Queued => queued += 1,
            Enqueued::RateLimited => limited += 1,
            Enqueued::Duplicate => panic!("keys are distinct"),
        }
    }
    assert_eq!((queued, limited), (20, 10));
    assert_eq!(count(&pool, "SELECT count(*) FROM hook_notice").await, 20);
}

#[tokio::test]
async fn a_batch_with_two_capabilities_returns_outcomes_in_input_order() {
    let (pool, _g, alice) = world().await;
    let batch = vec![notice(alice, "zeta", "z-1"), notice(alice, "alpha", "a-1"), notice(alice, "zeta", "z-1")];
    let out = hn::enqueue(&pool, &batch).await.unwrap();
    assert_eq!(out, vec![Enqueued::Queued, Enqueued::Queued, Enqueued::Duplicate]);
    assert!(hn::enqueue(&pool, &[]).await.unwrap().is_empty(), "an empty batch is a no-op");
}

#[tokio::test]
async fn due_live_selects_unsent_rows_of_live_instances_oldest_first_and_claims_skip_locked_rows() {
    let (pool, _g, alice) = world().await;
    insert_channel(&pool, "c2", "none").await;
    for (key, instance, age) in [("a", "c1", 30), ("b", "c2", 20), ("c", "c1", 10)] {
        let mut n = notice(alice, "echo", key);
        n.channel_instance = instance.into();
        n.conversation_ref = key.into();
        hn::enqueue(&pool, &[n]).await.unwrap();
        sqlx::query(&format!("UPDATE hook_notice SET created_at = now() - interval '{age} minutes' WHERE dedupe_key = '{key}'"))
            .execute(&pool)
            .await
            .unwrap();
    }
    let refs = |v: &[hn::DueNotice]| v.iter().map(|d| d.conversation_ref.clone()).collect::<Vec<_>>();
    let live = vec!["c1".to_string()];
    let due = hn::due_live(&pool, &live, 50).await.unwrap();
    assert_eq!(refs(&due), ["a", "c"], "only the live instance, oldest first");
    assert_eq!(refs(&hn::due_live(&pool, &live, 1).await.unwrap()), ["a"], "the limit applies");
    assert!(hn::due_live(&pool, &[], 50).await.unwrap().is_empty(), "no live instance, nothing due");
    assert_eq!(hn::pending_instances(&pool).await.unwrap(), ["c1", "c2"]);

    let id = due[0].id;
    let mut t1 = pool.begin().await.unwrap();
    assert_eq!(hn::claim(&mut *t1, id).await.unwrap().map(|d| d.text), Some(TEXT.to_string()));
    let mut t2 = pool.begin().await.unwrap();
    assert!(hn::claim(&mut *t2, id).await.unwrap().is_none(), "a locked row is skipped, not waited for");
    hn::mark_sent(&mut *t1, id).await.unwrap();
    t1.commit().await.unwrap();
    assert!(hn::claim(&mut *t2, id).await.unwrap().is_none(), "a sent row is never claimed again");
    t2.rollback().await.unwrap();
    assert_eq!(refs(&hn::due_live(&pool, &live, 50).await.unwrap()), ["c"]);
    assert_eq!(count(&pool, "SELECT count(*) FROM hook_notice").await, 3, "mark_sent keeps the row for the rate limit");
    let mut c = pool.acquire().await.unwrap();
    hn::delete(&mut *c, id).await.unwrap();
    assert_eq!(count(&pool, "SELECT count(*) FROM hook_notice").await, 2);
}

#[tokio::test]
async fn prune_deletes_rows_older_than_24_hours_sent_or_not() {
    let (pool, _g, alice) = world().await;
    for k in ["old-unsent", "old-sent", "young"] {
        hn::enqueue(&pool, &[notice(alice, "echo", k)]).await.unwrap();
    }
    sqlx::query("UPDATE hook_notice SET created_at = now() - interval '25 hours' WHERE dedupe_key LIKE 'old-%'")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE hook_notice SET sent_at = now() WHERE dedupe_key = 'old-sent'").execute(&pool).await.unwrap();
    assert_eq!(hn::prune(&pool).await.unwrap(), 2);
    assert_eq!(count(&pool, "SELECT count(*) FROM hook_notice WHERE dedupe_key = 'young'").await, 1);
    assert_eq!(hn::prune(&pool).await.unwrap(), 0, "idempotent");
}

#[tokio::test]
async fn erasing_a_conversation_removes_its_notices_by_ref_and_by_id() {
    for by_id in [false, true] {
        let (pool, _g, alice) = world().await;
        let room = load_or_create_conversation(&pool, "c1", "room").await.unwrap();
        load_or_create_conversation(&pool, "c1", "other").await.unwrap();
        for k in ["r-1", "r-2"] {
            hn::enqueue(&pool, &[notice(alice, "echo", k)]).await.unwrap();
        }
        let mut other = notice(alice, "echo", "o-1");
        other.conversation_ref = "other".into();
        hn::enqueue(&pool, &[other]).await.unwrap();
        let counts = if by_id {
            erase_by_id(&pool, room.0, PrincipalId(alice)).await.unwrap().unwrap()
        } else {
            erase(&pool, "c1", "room").await.unwrap().unwrap()
        };
        assert_eq!(counts.hook_notices, 2, "by_id={by_id}");
        let left: Vec<String> = sqlx::query_scalar("SELECT conversation_ref FROM hook_notice").fetch_all(&pool).await.unwrap();
        assert_eq!(left, ["other"], "the other conversation's notice stays (by_id={by_id})");
    }
}

#[tokio::test]
async fn erasing_a_principal_removes_only_its_notices() {
    let (pool, _g, alice) = world().await;
    let victim = insert_user(&pool, "victim", None, "disabled").await;
    // Erase once with nothing queued, so the flag/event are spent: the next erase's `audited` can only come from the notices.
    let first = erase_principal_rows(&pool, victim, PrincipalId(alice), "admin").await.unwrap();
    assert!(first.newly_erased && first.audited, "positive control: the first erase is audited on its own");
    for k in ["v-1", "v-2"] {
        hn::enqueue(&pool, &[notice(victim, "echo", k)]).await.unwrap();
    }
    hn::enqueue(&pool, &[notice(alice, "echo", "a-1")]).await.unwrap();
    let c = erase_principal_rows(&pool, victim, PrincipalId(alice), "admin").await.unwrap();
    assert_eq!(c.hook_notices_removed, 2);
    assert!(!c.newly_erased, "the user was already erased, so only the notices can have made this erase count");
    assert!(c.audited, "a notices-only erase still writes the audit row");
    assert_eq!(count(&pool, "SELECT count(*) FROM hook_notice").await, 1);
    let left: Uuid = sqlx::query_scalar("SELECT principal FROM hook_notice").fetch_one(&pool).await.unwrap();
    assert_eq!(left, alice);
    let again = erase_principal_rows(&pool, victim, PrincipalId(alice), "admin").await.unwrap();
    assert_eq!(again.hook_notices_removed, 0, "idempotent");
    assert!(!again.audited, "nothing removed, nothing audited");
}

#[tokio::test]
async fn backlog_counts_unsent_rows_and_has_no_give_up_state() {
    let (pool, _g, alice) = world().await;
    let b = hn::backlog(&pool).await.unwrap();
    assert_eq!((b.pending, b.oldest_age_secs, b.gave_up), (0, None, None));
    hn::enqueue(&pool, &[notice(alice, "cap", "k1"), notice(alice, "cap", "k2")])
        .await
        .unwrap();
    let b = hn::backlog(&pool).await.unwrap();
    assert_eq!((b.pending, b.gave_up), (2, None));
    assert!(b.oldest_age_secs.unwrap() >= 0.0);
    let id: Uuid = sqlx::query_scalar("SELECT id FROM hook_notice WHERE dedupe_key = 'k1'")
        .fetch_one(&pool)
        .await
        .unwrap();
    let mut conn = pool.acquire().await.unwrap();
    hn::mark_sent(&mut conn, id).await.unwrap();
    assert_eq!(hn::backlog(&pool).await.unwrap().pending, 1);
}

#[tokio::test]
async fn a_direct_row_is_erased_with_the_principal_and_with_its_conversation() {
    let (pool, _g, alice) = world().await;
    let bob = insert_user(&pool, "bob", None, "disabled").await;
    load_or_create_conversation(&pool, "c1", "room").await.unwrap();
    let ins = "INSERT INTO hook_notice (principal, capability, hook, channel_instance, conversation_ref, text, dedupe_key) \
               VALUES ($1, 'echo', 'direct', 'c1', $2, 't', $3)";
    for (p, r, k) in [(alice, "room", "direct:echo:a"), (bob, "other", "direct:echo:b")] {
        sqlx::query(ins).bind(p).bind(r).bind(k).execute(&pool).await.unwrap();
    }
    let counts = erase(&pool, "c1", "room").await.unwrap().unwrap();
    assert_eq!(counts.hook_notices, 1, "the direct row of the conversation");
    let c = erase_principal_rows(&pool, bob, PrincipalId(alice), "admin").await.unwrap();
    assert_eq!(c.hook_notices_removed, 1, "the direct row of the principal");
    assert_eq!(count(&pool, "SELECT count(*) FROM hook_notice").await, 0);
}

async fn direct(pool: &PgPool, n: &NewNotice) -> hn::DirectOutcome {
    let mut tx = pool.begin().await.unwrap();
    let out = hn::enqueue_direct(&mut tx, n).await.unwrap();
    tx.commit().await.unwrap();
    out
}

fn direct_notice(principal: Uuid, cap: &str, key: &str) -> NewNotice {
    NewNotice {
        hook: "direct".into(),
        turn_ref: None,
        dedupe_key: hn::direct_dedupe_key(cap, principal, key),
        ..notice(principal, cap, key)
    }
}

#[tokio::test]
async fn direct_rows_share_the_hourly_budget_with_hook_rows() {
    let (pool, _g, alice) = world().await;
    let hook_rows: Vec<NewNotice> = (0..19).map(|i| notice(alice, "echo", &format!("h{i}"))).collect();
    assert!(hn::enqueue(&pool, &hook_rows).await.unwrap().iter().all(|o| *o == Enqueued::Queued));
    assert_eq!(direct(&pool, &direct_notice(alice, "echo", "d1")).await, hn::DirectOutcome::Queued);
    match direct(&pool, &direct_notice(alice, "echo", "d2")).await {
        hn::DirectOutcome::RateLimited { oldest_age_secs } => assert!(oldest_age_secs >= 0),
        other => panic!("expected RateLimited, got {other:?}"),
    }
    assert_eq!(count(&pool, "SELECT count(*) FROM hook_notice").await, 20);
    assert_eq!(count(&pool, "SELECT count(*) FROM authz_audit WHERE reason = 'notice_rate_limited'").await, 1);
    let turn_ids = count(&pool, "SELECT count(*) FROM hook_notice WHERE hook = 'direct' AND turn_id IS NOT NULL").await;
    assert_eq!(turn_ids, 0, "a direct row has no turn id");
}

#[tokio::test]
async fn concurrent_hook_and_direct_enqueues_cannot_exceed_twenty() {
    let (pool, _g, alice) = world().await;
    let mut tasks = Vec::new();
    for i in 0..30 {
        let pool = pool.clone();
        tasks.push(tokio::spawn(async move {
            if i % 2 == 0 {
                hn::enqueue(&pool, &[notice(alice, "echo", &format!("h{i}"))]).await.unwrap();
            } else {
                direct(&pool, &direct_notice(alice, "echo", &format!("d{i}"))).await;
            }
        }));
    }
    for t in tasks {
        t.await.unwrap();
    }
    assert_eq!(count(&pool, "SELECT count(*) FROM hook_notice").await, 20);
}

#[tokio::test]
async fn the_same_key_for_two_users_is_two_rows() {
    let (pool, _g, alice) = world().await;
    let bob = insert_user(&pool, "bob", None, "active").await;
    assert_eq!(direct(&pool, &direct_notice(alice, "echo", "same")).await, hn::DirectOutcome::Queued);
    assert_eq!(direct(&pool, &direct_notice(bob, "echo", "same")).await, hn::DirectOutcome::Queued);
    assert_eq!(count(&pool, "SELECT count(*) FROM hook_notice").await, 2);
}

#[tokio::test]
async fn a_repeated_direct_key_is_a_duplicate_with_no_row_audit_or_count() {
    let (pool, _g, alice) = world().await;
    let n = direct_notice(alice, "echo", "once");
    assert_eq!(direct(&pool, &n).await, hn::DirectOutcome::Queued);
    assert_eq!(direct(&pool, &n).await, hn::DirectOutcome::Duplicate);
    assert_eq!(count(&pool, "SELECT count(*) FROM hook_notice").await, 1);
    assert_eq!(count(&pool, "SELECT count(*) FROM authz_audit WHERE reason = 'notice_queued'").await, 1);
}

#[tokio::test]
async fn an_existing_hook_enqueue_is_unchanged() {
    let (pool, _g, alice) = world().await;
    let turn = notice(alice, "echo", &hn::turn_dedupe_key("t-1", "kubeclaw/on_tool_result", "echo"));
    let event = notice(alice, "echo", &hn::event_dedupe_key(Uuid::new_v4(), "echo"));
    let first = hn::enqueue(&pool, &[turn.clone(), event, turn]).await.unwrap();
    assert_eq!(first, [Enqueued::Queued, Enqueued::Queued, Enqueued::Duplicate]);
    assert_eq!(count(&pool, "SELECT count(*) FROM hook_notice WHERE hook <> 'direct'").await, 2);
}
