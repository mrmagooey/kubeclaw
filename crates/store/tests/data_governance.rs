//! Store half of docs/specs/2026-12-01-v2-data-governance.md (section 14, "Store"): migration 0094, idle-conversation selection, the
//! hold, `erase_by_id_as`, `has_open_work`, the self-erase pending table, the audit export batch, the restore marker and
//! `erase_principal_rows` with `via` `'self'`.
use chrono::{DateTime, Duration, Utc};
use kubeclaw_store::audit::{build_export_batch, export_batch, export_cutoff, ExportFilters};
use kubeclaw_store::conversation::{
    erase_by_id, erase_by_id_as, get_conversation_admin, has_open_work, idle_candidates,
    idle_counts, list_conversations, load_or_create_conversation, set_hold, EraseBy, OwnerFilter,
    Scope, SetHold,
};
use kubeclaw_store::principal_erase::erase_principal_rows;
use kubeclaw_store::volume::{newest_restore_marker, release_restore_hold, restore_hold};
use kubeclaw_store::{self_erase, PrincipalId};
use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
use sqlx::{Executor, PgPool};
use uuid::Uuid;

async fn db() -> (PgPool, kubeclaw_test_support::Guard) {
    kubeclaw_test_support::fresh_db_with(sqlx::postgres::PgPoolOptions::new().max_connections(5))
        .await
}

async fn conv(pool: &PgPool, instance: &str, r: &str) -> Uuid {
    load_or_create_conversation(pool, instance, r)
        .await
        .unwrap()
        .0
}

/// A conversation whose only activity is `days` days old: `created_at` and (when `with_message`) one message are backdated.
async fn aged(pool: &PgPool, instance: &str, r: &str, days: i64, with_message: bool) -> Uuid {
    let id = conv(pool, instance, r).await;
    let at = Utc::now() - Duration::days(days);
    sqlx::query("UPDATE conversation SET created_at = $2 WHERE id = $1")
        .bind(id)
        .bind(at)
        .execute(pool)
        .await
        .unwrap();
    if with_message {
        add_message(pool, id, at).await;
    }
    id
}

async fn add_message(pool: &PgPool, conv: Uuid, at: DateTime<Utc>) {
    sqlx::query("INSERT INTO message (conversation_id, role, content, created_at) VALUES ($1, 'user', '[]'::jsonb, $2)")
        .bind(conv)
        .bind(at)
        .execute(pool)
        .await
        .unwrap();
}

async fn set_instance_days(pool: &PgPool, instance: &str, days: Option<i32>) {
    sqlx::query("UPDATE channel_instance SET conversation_retention_days = $2 WHERE id = $1")
        .bind(instance)
        .bind(days)
        .execute(pool)
        .await
        .unwrap();
}

async fn ids(pool: &PgPool, default_days: i32, scope: Scope<'_>) -> Vec<Uuid> {
    idle_candidates(pool, default_days, scope, None, 1000)
        .await
        .unwrap()
        .into_iter()
        .map(|i| i.id)
        .collect()
}

async fn count(pool: &PgPool, sql: &str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

// ---------------------------------------------------------------- migration 0094

#[tokio::test]
async fn migration_0094_adds_the_columns_defaults_constraint_and_tables() {
    let (pool, _g) = db().await;
    insert_channel(&pool, "dev", "none").await;
    let c = conv(&pool, "dev", "r").await;
    let hold: bool = sqlx::query_scalar("SELECT retention_hold FROM conversation WHERE id = $1")
        .bind(c)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(!hold, "retention_hold defaults to false");
    let days: Option<i32> = sqlx::query_scalar(
        "SELECT conversation_retention_days FROM channel_instance WHERE id = 'dev'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(days, None, "NULL = the deployment default");
    for ok in [Some(0), Some(1), Some(3650), None] {
        set_instance_days(&pool, "dev", ok).await;
    }
    for bad in [-1, 3651] {
        let r = sqlx::query(
            "UPDATE channel_instance SET conversation_retention_days = $1 WHERE id = 'dev'",
        )
        .bind(bad)
        .execute(&pool)
        .await;
        assert!(r.is_err(), "{bad} violates the CHECK");
    }
    // self_erase_request: columns, cascade from the user and from the instance.
    let u = insert_user(&pool, "u", None, "active").await;
    self_erase::upsert(&pool, u, "dev", "ref", 120)
        .await
        .unwrap();
    sqlx::query(r#"DELETE FROM "user" WHERE id = $1"#)
        .bind(u)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        count(&pool, "SELECT count(*) FROM self_erase_request").await,
        0,
        "ON DELETE CASCADE from user"
    );
    let u2 = insert_user(&pool, "u2", None, "active").await;
    self_erase::upsert(&pool, u2, "dev", "ref", 120)
        .await
        .unwrap();
    sqlx::query("DELETE FROM channel_instance WHERE id = 'dev'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        count(&pool, "SELECT count(*) FROM self_erase_request").await,
        0,
        "ON DELETE CASCADE from the instance"
    );
    let idx: i64 = count(
        &pool,
        "SELECT count(*) FROM pg_indexes WHERE indexname = 'self_erase_request_expires_idx'",
    )
    .await;
    assert_eq!(idx, 1);
    // kubeclaw_restore: empty, id BIGSERIAL, restored_at defaults to the statement clock.
    assert_eq!(
        count(&pool, "SELECT count(*) FROM kubeclaw_restore").await,
        0
    );
    sqlx::query("INSERT INTO kubeclaw_restore (dump) VALUES ('x')")
        .execute(&pool)
        .await
        .unwrap();
    let m = newest_restore_marker(&pool).await.unwrap().unwrap();
    assert!(m.released_at.is_none() && m.released_by.is_none() && m.dump.as_deref() == Some("x"));
    assert!(Utc::now() - m.restored_at < Duration::minutes(5));
}

// ---------------------------------------------------------------- idle selection

#[tokio::test]
async fn idle_selection_uses_the_last_message_else_created_at() {
    let (pool, _g) = db().await;
    insert_channel(&pool, "dev", "none").await;
    let old_no_msg = aged(&pool, "dev", "a", 40, false).await; // created_at fallback
    let old_with_msg = aged(&pool, "dev", "b", 40, true).await;
    let fresh = aged(&pool, "dev", "c", 1, false).await;
    // `old_recent`: created long ago but a message 2 days ago keeps it.
    let old_recent = aged(&pool, "dev", "d", 40, true).await;
    add_message(&pool, old_recent, Utc::now() - Duration::days(2)).await;

    let got = idle_candidates(&pool, 30, Scope::Policy(None), None, 100)
        .await
        .unwrap();
    let got_ids: Vec<Uuid> = got.iter().map(|i| i.id).collect();
    assert_eq!(got_ids.len(), 2, "{got:?}");
    assert!(got_ids.contains(&old_no_msg) && got_ids.contains(&old_with_msg));
    assert!(
        !got_ids.contains(&fresh) && !got_ids.contains(&old_recent),
        "a recent message keeps the conversation"
    );
    let a = got.iter().find(|i| i.id == old_no_msg).unwrap();
    assert_eq!(
        (a.instance.as_str(), a.conversation_ref.as_str()),
        ("dev", "a")
    );
    assert!(Utc::now() - a.last_activity > Duration::days(39));
    // a new message now keeps `old_with_msg` too
    add_message(&pool, old_with_msg, Utc::now()).await;
    assert_eq!(ids(&pool, 30, Scope::Policy(None)).await, vec![old_no_msg]);
}

#[tokio::test]
async fn the_instance_override_beats_the_default_zero_means_keep_and_null_means_default() {
    let (pool, _g) = db().await;
    insert_channel(&pool, "a", "none").await;
    insert_channel(&pool, "b", "none").await;
    insert_channel(&pool, "c", "none").await;
    let ca = aged(&pool, "a", "r", 10, true).await;
    let cb = aged(&pool, "b", "r", 10, true).await;
    let cc = aged(&pool, "c", "r", 10, true).await;
    // default 0 (keep) and no overrides: nothing.
    assert!(ids(&pool, 0, Scope::Policy(None)).await.is_empty());
    // default 30: nothing is 30 days idle; override a=5 selects it, b=0 keeps, c=NULL follows the default.
    set_instance_days(&pool, "a", Some(5)).await;
    set_instance_days(&pool, "b", Some(0)).await;
    assert_eq!(ids(&pool, 30, Scope::Policy(None)).await, vec![ca]);
    // default 7: c (NULL) is selected by the default, b stays kept by its 0, a by its 5.
    let mut got = ids(&pool, 7, Scope::Policy(None)).await;
    got.sort();
    let mut want = vec![ca, cc];
    want.sort();
    assert_eq!(got, want);
    assert!(
        !got.contains(&cb),
        "an override of 0 keeps even under a default"
    );
    // override larger than the age keeps despite a small default
    set_instance_days(&pool, "a", Some(100)).await;
    assert_eq!(ids(&pool, 7, Scope::Policy(None)).await, vec![cc]);
    // narrowing to one instance
    assert!(ids(&pool, 7, Scope::Policy(Some("a"))).await.is_empty());
    assert_eq!(ids(&pool, 7, Scope::Policy(Some("c"))).await, vec![cc]);
    // a uniform hypothetical policy ignores overrides (b's 0 and a's 100 included)
    assert_eq!(ids(&pool, 0, Scope::Days(5, None)).await.len(), 3);
    assert!(ids(&pool, 0, Scope::Days(11, None)).await.is_empty());
    assert_eq!(ids(&pool, 0, Scope::Days(5, Some("b"))).await, vec![cb]);
}

#[tokio::test]
async fn a_held_conversation_is_skipped_and_the_keyset_orders_oldest_first_without_repeats() {
    let (pool, _g) = db().await;
    insert_channel(&pool, "dev", "none").await;
    let mut want = Vec::new();
    for (i, d) in [50, 40, 30, 20, 12].into_iter().enumerate() {
        want.push(aged(&pool, "dev", &format!("r{i}"), d, true).await);
    }
    let held = aged(&pool, "dev", "held", 60, true).await;
    assert_eq!(
        set_hold(&pool, held, true, PrincipalId(Uuid::new_v4()))
            .await
            .unwrap(),
        SetHold::Changed
    );

    let all = idle_candidates(&pool, 10, Scope::Policy(None), None, 100)
        .await
        .unwrap();
    assert_eq!(
        all.iter().map(|i| i.id).collect::<Vec<_>>(),
        want,
        "oldest first; held excluded"
    );
    // paging by the keyset, two at a time: every conversation once, in order
    let mut seen = Vec::new();
    let mut after = None;
    loop {
        let page = idle_candidates(&pool, 10, Scope::Policy(None), after, 2)
            .await
            .unwrap();
        if page.is_empty() {
            break;
        }
        after = page.last().map(|i| (i.last_activity, i.id));
        seen.extend(page.iter().map(|i| i.id));
    }
    assert_eq!(seen, want);
    // tie on last_activity: ordered by id, none skipped or repeated
    let at = Utc::now() - Duration::days(90);
    let mut tied = Vec::new();
    for i in 0..4 {
        let c = conv(&pool, "dev", &format!("tie{i}")).await;
        sqlx::query("UPDATE conversation SET created_at = $2 WHERE id = $1")
            .bind(c)
            .bind(at)
            .execute(&pool)
            .await
            .unwrap();
        tied.push(c);
    }
    tied.sort();
    let mut seen = Vec::new();
    let mut after = None;
    loop {
        let page = idle_candidates(&pool, 10, Scope::Policy(None), after, 3)
            .await
            .unwrap();
        if page.is_empty() {
            break;
        }
        after = page.last().map(|i| (i.last_activity, i.id));
        seen.extend(page.iter().map(|i| i.id));
    }
    assert_eq!(&seen[..4], &tied[..], "ties by id");
    assert_eq!(seen.len(), 9);
}

#[tokio::test]
async fn idle_counts_match_the_candidates_and_count_held_ones_separately() {
    let (pool, _g) = db().await;
    insert_channel(&pool, "dev", "none").await;
    insert_channel(&pool, "other", "none").await;
    let c1 = aged(&pool, "dev", "1", 40, true).await;
    let _c2 = aged(&pool, "dev", "2", 20, true).await;
    let h = aged(&pool, "dev", "h", 90, true).await;
    let _o = aged(&pool, "other", "o", 25, true).await;
    aged(&pool, "dev", "fresh", 1, true).await;
    set_hold(&pool, h, true, PrincipalId(Uuid::new_v4()))
        .await
        .unwrap();

    let counts = idle_counts(&pool, 10, Scope::Policy(None)).await.unwrap();
    let cands = idle_candidates(&pool, 10, Scope::Policy(None), None, 100)
        .await
        .unwrap();
    assert_eq!((counts.total, counts.held), (4, 1));
    assert_eq!(
        cands.len() as i64,
        counts.total - counts.held,
        "would_delete = candidates"
    );
    assert_eq!(
        counts.oldest,
        Some(cands[0].last_activity),
        "the timestamps range over the not-held ones (the held 90-day one is excluded)"
    );
    assert_eq!(counts.newest, Some(cands.last().unwrap().last_activity));
    assert_eq!(cands[0].id, c1);
    // narrowed, and with a uniform days
    let c = idle_counts(&pool, 10, Scope::Policy(Some("dev")))
        .await
        .unwrap();
    assert_eq!((c.total, c.held), (3, 1));
    let c = idle_counts(&pool, 0, Scope::Days(30, None)).await.unwrap();
    assert_eq!((c.total, c.held), (2, 1), "40 and the held 90");
    // nothing selected: zero counts and no timestamps
    let c = idle_counts(&pool, 0, Scope::Policy(None)).await.unwrap();
    assert_eq!((c.total, c.held, c.oldest, c.newest), (0, 0, None, None));
}

// ---------------------------------------------------------------- hold

#[tokio::test]
async fn set_hold_audits_only_a_change_and_the_admin_rows_show_it() {
    let (pool, _g) = db().await;
    insert_channel(&pool, "dev", "none").await;
    let admin = insert_user(&pool, "root", None, "active").await;
    let c = conv(&pool, "dev", "r").await;
    assert_eq!(
        set_hold(&pool, Uuid::new_v4(), true, PrincipalId(admin))
            .await
            .unwrap(),
        SetHold::NotFound
    );
    assert_eq!(
        set_hold(&pool, c, false, PrincipalId(admin)).await.unwrap(),
        SetHold::Unchanged
    );
    assert_eq!(
        count(&pool, "SELECT count(*) FROM authz_audit").await,
        0,
        "a no-op writes no row"
    );
    assert_eq!(
        set_hold(&pool, c, true, PrincipalId(admin)).await.unwrap(),
        SetHold::Changed
    );
    assert_eq!(
        set_hold(&pool, c, true, PrincipalId(admin)).await.unwrap(),
        SetHold::Unchanged
    );
    assert!(
        get_conversation_admin(&pool, c)
            .await
            .unwrap()
            .unwrap()
            .retention_hold
    );
    let listed = list_conversations(&pool, None, &OwnerFilter::Any, None, None, 10)
        .await
        .unwrap();
    assert!(listed[0].retention_hold);
    assert_eq!(
        set_hold(&pool, c, false, PrincipalId(admin)).await.unwrap(),
        SetHold::Changed
    );
    assert!(
        !get_conversation_admin(&pool, c)
            .await
            .unwrap()
            .unwrap()
            .retention_hold
    );
    type Row = (Option<Uuid>, String, String, String, String, Option<String>);
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT principal, verb, resource, verdict, reason, via FROM authz_audit ORDER BY id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(
        rows[0],
        (
            Some(admin),
            "admin".into(),
            format!("conversation:{c}"),
            "allow".into(),
            "retention_hold false -> true".into(),
            Some("admin".into())
        )
    );
    assert_eq!(rows[1].4, "retention_hold true -> false");
}

// ---------------------------------------------------------------- erase_by_id_as

async fn audit_of(pool: &PgPool, c: Uuid) -> Vec<(Option<Uuid>, String, String, Option<String>)> {
    sqlx::query_as(
        "SELECT principal, verb, reason, via FROM authz_audit WHERE resource = $1 ORDER BY id",
    )
    .bind(format!("conversation:{c}"))
    .fetch_all(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn retention_erase_audits_principal_null_via_retention_and_rechecks_hold_and_idleness() {
    let (pool, _g) = db().await;
    insert_channel(&pool, "dev", "none").await;
    let admin = insert_user(&pool, "root", None, "active").await;

    let idle = aged(&pool, "dev", "idle", 40, true).await;
    let counts = erase_by_id_as(&pool, idle, EraseBy::Retention { default_days: 30 })
        .await
        .unwrap()
        .expect("idle conversation is erased");
    assert_eq!((counts.conversation_id, counts.messages), (idle, 1));
    assert_eq!(count(&pool, "SELECT count(*) FROM conversation").await, 0);
    let rows = audit_of(&pool, idle).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(
        (rows[0].0, rows[0].1.as_str(), rows[0].3.as_deref()),
        (None, "admin", Some("retention"))
    );
    assert!(rows[0].2.starts_with("conversation erased by retention policy (idle > 30 days): messages=1 attachments=0 blobs=0 tasks_scrubbed=0 schedules_cancelled=0"), "{}", rows[0].2);

    // Held since selection: Ok(None), nothing changed, no audit row.
    let held = aged(&pool, "dev", "held", 40, true).await;
    set_hold(&pool, held, true, PrincipalId(admin))
        .await
        .unwrap();
    assert!(
        erase_by_id_as(&pool, held, EraseBy::Retention { default_days: 30 })
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(count(&pool, "SELECT count(*) FROM message").await, 1);
    assert!(audit_of(&pool, held)
        .await
        .iter()
        .all(|r| r.3.as_deref() != Some("retention")));
    // ... but the admin erase ignores the hold (D5).
    assert!(erase_by_id(&pool, held, PrincipalId(admin))
        .await
        .unwrap()
        .is_some());

    // Active since selection (a message newer than the cutoff): Ok(None).
    let active = aged(&pool, "dev", "active", 40, true).await;
    add_message(&pool, active, Utc::now()).await;
    assert!(
        erase_by_id_as(&pool, active, EraseBy::Retention { default_days: 30 })
            .await
            .unwrap()
            .is_none()
    );
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM message WHERE conversation_id = $1")
        .bind(active)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n, 2, "nothing was erased");
    // Younger than the stated days (policy changed since selection): Ok(None); an unknown id: Ok(None).
    let young = aged(&pool, "dev", "young", 5, true).await;
    assert!(
        erase_by_id_as(&pool, young, EraseBy::Retention { default_days: 30 })
            .await
            .unwrap()
            .is_none()
    );
    assert!(erase_by_id_as(
        &pool,
        Uuid::new_v4(),
        EraseBy::Retention { default_days: 30 }
    )
    .await
    .unwrap()
    .is_none());
    // Channel is not addressable by id.
    assert!(erase_by_id_as(&pool, young, EraseBy::Channel)
        .await
        .is_err());
}

#[tokio::test]
async fn self_erase_and_admin_erase_audit_their_actor() {
    let (pool, _g) = db().await;
    insert_channel(&pool, "dev", "none").await;
    let user = insert_user(&pool, "me", None, "active").await;
    let admin = insert_user(&pool, "root", None, "active").await;
    let c1 = conv(&pool, "dev", "one").await;
    let c2 = conv(&pool, "dev", "two").await;
    erase_by_id_as(&pool, c1, EraseBy::SelfErase(user))
        .await
        .unwrap()
        .unwrap();
    erase_by_id(&pool, c2, PrincipalId(admin))
        .await
        .unwrap()
        .unwrap();
    let r1 = audit_of(&pool, c1).await;
    assert_eq!(
        (r1[0].0, r1[0].1.as_str(), r1[0].3.as_deref()),
        (Some(user), "admin", Some("self"))
    );
    assert!(
        r1[0]
            .2
            .starts_with("conversation erased by self-erasure: messages=0"),
        "{}",
        r1[0].2
    );
    let r2 = audit_of(&pool, c2).await;
    assert_eq!((r2[0].0, r2[0].3.as_deref()), (Some(admin), Some("admin")));
    assert!(
        r2[0].2.starts_with("conversation erased by admin: "),
        "the admin wording is unchanged: {}",
        r2[0].2
    );
}

// ---------------------------------------------------------------- has_open_work

/// S4-3 (docs/specs/2026-12-03-v2-scenario-review-fixes.md): an unfinished durable `turn` row is open work, found by `conversation_id` and
/// by (instance, ref) (a queued inbound row has no conversation id yet); an ended row and another conversation's row are not.
#[tokio::test]
async fn has_open_work_counts_unfinished_turn_rows_by_id_and_by_ref() {
    use kubeclaw_store::fence::Fence;
    use kubeclaw_store::turn::{end, get, insert_running, EndReason, NewTurn, TurnKind};
    let (pool, _g) = db().await;
    insert_channel(&pool, "dev", "none").await;
    let user = insert_user(&pool, "u", None, "active").await;
    let c = conv(&pool, "dev", "room").await;
    let _other = conv(&pool, "dev", "elsewhere").await;
    let new = |r: &str, conversation_id: Option<Uuid>| NewTurn {
        id: Uuid::new_v4(),
        kind: TurnKind::Inbound,
        channel_instance_id: "dev".into(),
        conversation_ref: r.into(),
        principal_id: user,
        conversation_id,
        source_ref: None,
        payload: Some(serde_json::json!({"text": "hello"})),
        owner: Uuid::new_v4(),
        lease: std::time::Duration::from_secs(60),
        resume: None,
        admitted_by: None,
        owner_subject: None,
    };
    let put = |row: NewTurn| {
        let pool = pool.clone();
        async move {
            let mut conn = pool.acquire().await.unwrap();
            insert_running(&mut conn, &row).await.unwrap();
            row.id
        }
    };
    assert!(!has_open_work(&pool, c).await.unwrap());
    // Another conversation's unfinished row does not count.
    put(new("elsewhere", None)).await;
    assert!(
        !has_open_work(&pool, c).await.unwrap(),
        "another conversation's turn"
    );
    // By ref only (no conversation_id yet).
    let by_ref = put(new("room", None)).await;
    assert!(
        has_open_work(&pool, c).await.unwrap(),
        "an unfinished turn found by (instance, ref)"
    );
    let row = get(&pool, by_ref).await.unwrap().unwrap();
    assert!(end(&pool, &Fence::of(&row), EndReason::Completed)
        .await
        .unwrap());
    assert!(
        !has_open_work(&pool, c).await.unwrap(),
        "an ended turn is finished work"
    );
    // By conversation id.
    let by_id = put(new("room", Some(c))).await;
    assert!(
        has_open_work(&pool, c).await.unwrap(),
        "an unfinished turn found by conversation id"
    );
    let row = get(&pool, by_id).await.unwrap().unwrap();
    assert!(end(&pool, &Fence::of(&row), EndReason::Failed)
        .await
        .unwrap());
    assert!(!has_open_work(&pool, c).await.unwrap());
}

#[tokio::test]
async fn has_open_work_sees_each_cause_and_ignores_finished_work() {
    let (pool, _g) = db().await;
    insert_channel(&pool, "dev", "none").await;
    let user = insert_user(&pool, "u", None, "active").await;
    let c = conv(&pool, "dev", "room").await;
    assert!(!has_open_work(&pool, c).await.unwrap());

    // an approval request: pending counts, resolved does not; another conversation's does not.
    let insert_approval = |state: &'static str, r: &'static str| {
        let pool = pool.clone();
        async move {
            sqlx::query(
                "INSERT INTO approval_request (id, principal, turn_id, channel_instance, conversation_ref, tool, source, reasons, arguments_sha256, state, expires_at, decided_at) \
                 VALUES (gen_random_uuid(), $1, 't', 'dev', $2, 'tool', '{}'::jsonb, '[]'::jsonb, 'x', $3, now() + interval '1 hour', CASE WHEN $3 = 'pending' THEN NULL ELSE now() END)",
            )
            .bind(user)
            .bind(r)
            .bind(state)
            .execute(&pool)
            .await
            .unwrap();
        }
    };
    insert_approval("denied", "room").await;
    insert_approval("pending", "elsewhere").await;
    assert!(!has_open_work(&pool, c).await.unwrap());
    insert_approval("pending", "room").await;
    assert!(has_open_work(&pool, c).await.unwrap(), "a pending approval");
    sqlx::query("UPDATE approval_request SET state = 'expired', decided_at = now()")
        .execute(&pool)
        .await
        .unwrap();
    assert!(!has_open_work(&pool, c).await.unwrap());

    // a task: running counts, finished does not.
    let task: Uuid = sqlx::query_scalar(
        "INSERT INTO task (source, capability, external_id, external_key, principal, channel_instance_id, conversation_ref, conversation_id, \
                           origin_turn_id, description, deadline_at) \
         VALUES ('capability', 'cap', 'k', 'k', $1, 'dev', 'room', $2, 't0', 'd', now() + interval '1 hour') RETURNING id",
    )
    .bind(user)
    .bind(c)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(has_open_work(&pool, c).await.unwrap(), "a running task");
    sqlx::query("UPDATE task SET status = 'cancelled', ended_at = now(), cancelled_by = 'test' WHERE id = $1").bind(task).execute(&pool).await.unwrap();
    assert!(!has_open_work(&pool, c).await.unwrap());

    // an agent run: pending, running and waiting count; each terminal status does not.
    let run = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO agent_run (id, profile, mode, principal, conversation_id, channel_instance_id, conversation_ref, parent_turn_id, parent_tool_use_id, \
                                status, profile_snapshot, effective_tools, task_text) \
         VALUES ($1, 'general', 'foreground', $2, $3, 'dev', 'room', 't', 'u', 'completed', '{}', '[]', '')",
    )
    .bind(run)
    .bind(user)
    .bind(c)
    .execute(&pool)
    .await
    .unwrap();
    for terminal in [
        "completed",
        "max_iterations",
        "context_exhausted",
        "timed_out",
        "cancelled",
        "failed",
    ] {
        sqlx::query("UPDATE agent_run SET status = $2 WHERE id = $1")
            .bind(run)
            .bind(terminal)
            .execute(&pool)
            .await
            .unwrap();
        assert!(
            !has_open_work(&pool, c).await.unwrap(),
            "{terminal} is terminal"
        );
    }
    for open in ["pending", "running", "waiting"] {
        sqlx::query("UPDATE agent_run SET status = $2 WHERE id = $1")
            .bind(run)
            .bind(open)
            .execute(&pool)
            .await
            .unwrap();
        assert!(
            has_open_work(&pool, c).await.unwrap(),
            "{open} is open work"
        );
    }
}

#[tokio::test]
async fn a_live_schedule_is_open_work_and_a_cancelled_or_failed_one_is_not() {
    let (pool, _g) = db().await;
    insert_channel(&pool, "dev", "none").await;
    let user = insert_user(&pool, "u", None, "active").await;
    let c = conv(&pool, "dev", "room").await;
    let other = conv(&pool, "dev", "elsewhere").await;
    let sched: Uuid = sqlx::query_scalar(
        "INSERT INTO schedule (principal, channel_instance_id, conversation_ref, payload, trigger_kind, run_at, next_fire_at) \
         VALUES ($1, 'dev', 'room', 'remind me', 'one_shot', now() + interval '180 days', now() + interval '180 days') RETURNING id",
    )
    .bind(user)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(
        has_open_work(&pool, c).await.unwrap(),
        "a one-shot reminder months away keeps the conversation"
    );
    assert!(
        !has_open_work(&pool, other).await.unwrap(),
        "another conversation is unaffected"
    );
    sqlx::query(
        "UPDATE schedule SET cancelled_at = now(), cancelled_by = 'admin:test' WHERE id = $1",
    )
    .bind(sched)
    .execute(&pool)
    .await
    .unwrap();
    assert!(!has_open_work(&pool, c).await.unwrap(), "cancelled");
    sqlx::query("UPDATE schedule SET cancelled_at = NULL, cancelled_by = NULL, failed_reason = 'grant revoked' WHERE id = $1").bind(sched).execute(&pool).await.unwrap();
    assert!(!has_open_work(&pool, c).await.unwrap(), "failed");
    sqlx::query("UPDATE schedule SET failed_reason = NULL WHERE id = $1")
        .bind(sched)
        .execute(&pool)
        .await
        .unwrap();
    assert!(has_open_work(&pool, c).await.unwrap(), "live again");
    // A one-shot that already fired is retired at `infinity` with no cancel or failure: it is finished, not open work.
    sqlx::query("UPDATE schedule SET next_fire_at = 'infinity'::timestamptz WHERE id = $1")
        .bind(sched)
        .execute(&pool)
        .await
        .unwrap();
    assert!(
        !has_open_work(&pool, c).await.unwrap(),
        "a fired one-shot is retired"
    );
}

// ---------------------------------------------------------------- self_erase pending table

#[tokio::test]
async fn the_pending_table_upserts_refreshes_is_single_use_expires_and_prunes() {
    let (pool, _g) = db().await;
    insert_channel(&pool, "dev", "none").await;
    insert_channel(&pool, "dev2", "none").await;
    let u = insert_user(&pool, "u", None, "active").await;
    let v = insert_user(&pool, "v", None, "active").await;
    assert!(!self_erase::pending(&pool, u, "dev", "r").await.unwrap());
    self_erase::upsert(&pool, u, "dev", "r", 120).await.unwrap();
    assert!(self_erase::pending(&pool, u, "dev", "r").await.unwrap());
    // keyed by (principal, instance, ref)
    assert!(!self_erase::pending(&pool, v, "dev", "r").await.unwrap());
    assert!(!self_erase::pending(&pool, u, "dev2", "r").await.unwrap());
    assert!(!self_erase::pending(&pool, u, "dev", "other").await.unwrap());
    assert!(!self_erase::consume(&pool, u, "dev", "other").await.unwrap());
    // a second request refreshes the window (and keeps one row)
    sqlx::query("UPDATE self_erase_request SET expires_at = now() + interval '5 seconds'")
        .execute(&pool)
        .await
        .unwrap();
    self_erase::upsert(&pool, u, "dev", "r", 120).await.unwrap();
    assert_eq!(
        count(&pool, "SELECT count(*) FROM self_erase_request").await,
        1
    );
    let left: f64 = sqlx::query_scalar(
        "SELECT extract(epoch FROM expires_at - now())::float8 FROM self_erase_request",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(left > 100.0 && left <= 120.0, "{left}");
    // single use
    assert!(self_erase::consume(&pool, u, "dev", "r").await.unwrap());
    assert!(!self_erase::consume(&pool, u, "dev", "r").await.unwrap());
    assert!(!self_erase::pending(&pool, u, "dev", "r").await.unwrap());
    // expiry: neither pending nor consumable, and the row is left for the pruner
    self_erase::upsert(&pool, u, "dev", "r", 120).await.unwrap();
    sqlx::query("UPDATE self_erase_request SET expires_at = now() - interval '1 second'")
        .execute(&pool)
        .await
        .unwrap();
    assert!(!self_erase::pending(&pool, u, "dev", "r").await.unwrap());
    assert!(
        !self_erase::consume(&pool, u, "dev", "r").await.unwrap(),
        "an expired row is not consumable"
    );
    assert_eq!(
        count(&pool, "SELECT count(*) FROM self_erase_request").await,
        1
    );
    // prune: removes only the expired
    self_erase::upsert(&pool, v, "dev", "r", 120).await.unwrap();
    assert_eq!(self_erase::prune(&pool).await.unwrap(), 1);
    assert!(self_erase::pending(&pool, v, "dev", "r").await.unwrap());
    assert_eq!(self_erase::prune(&pool).await.unwrap(), 0);
}

// ---------------------------------------------------------------- erase_principal_rows via

#[tokio::test]
async fn erase_principal_rows_audits_the_given_via_and_deletes_the_pending_row() {
    let (pool, _g) = db().await;
    insert_channel(&pool, "dev", "none").await;
    let victim = insert_user(&pool, "victim", Some("v@example.org"), "disabled").await;
    let admin = insert_user(&pool, "root", None, "active").await;
    self_erase::upsert(&pool, victim, "dev", "r", 120)
        .await
        .unwrap();

    let c = erase_principal_rows(&pool, victim, PrincipalId(victim), "self")
        .await
        .unwrap();
    assert!(c.newly_erased && c.audited);
    assert_eq!(
        count(&pool, "SELECT count(*) FROM self_erase_request").await,
        0,
        "the pending confirmation goes with the principal's rows"
    );
    let (principal, via, resource): (Option<Uuid>, Option<String>, String) =
        sqlx::query_as("SELECT principal, via, resource FROM authz_audit WHERE reason LIKE 'principal data erased:%'").fetch_one(&pool).await.unwrap();
    assert_eq!(
        (principal, via.as_deref(), resource),
        (Some(victim), Some("self"), format!("user:{victim}"))
    );

    // The admin path keeps `via` 'admin'.
    let victim2 = insert_user(&pool, "victim2", Some("w@example.org"), "disabled").await;
    erase_principal_rows(&pool, victim2, PrincipalId(admin), "admin")
        .await
        .unwrap();
    let via2: Option<String> =
        sqlx::query_scalar("SELECT via FROM authz_audit WHERE resource = $1")
            .bind(format!("user:{victim2}"))
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(via2.as_deref(), Some("admin"));
}

#[tokio::test]
async fn cancel_task_as_names_the_actor_and_admin_cancel_task_is_the_admin_wrapper() {
    use kubeclaw_store::task::{admin_cancel_task, cancel_task_as, CancelTaskOutcome, TaskId};
    let (pool, _g) = db().await;
    insert_channel(&pool, "dev", "none").await;
    let user = insert_user(&pool, "u", None, "active").await;
    let mut ids = Vec::new();
    for k in ["a", "b"] {
        let id: Uuid = sqlx::query_scalar(
            "INSERT INTO task (source, capability, external_id, external_key, principal, channel_instance_id, conversation_ref, origin_turn_id, description, deadline_at) \
             VALUES ('capability', 'cap', $2, $2, $1, 'dev', 'room', 't0', 'd', now() + interval '1 hour') RETURNING id",
        )
        .bind(user)
        .bind(k)
        .fetch_one(&pool)
        .await
        .unwrap();
        ids.push(id);
    }
    assert!(matches!(
        cancel_task_as(&pool, TaskId(ids[0]), PrincipalId(user), "self")
            .await
            .unwrap(),
        CancelTaskOutcome::Cancelled
    ));
    assert!(matches!(
        admin_cancel_task(&pool, TaskId(ids[1]), PrincipalId(user))
            .await
            .unwrap(),
        CancelTaskOutcome::Cancelled
    ));
    let by = |id: Uuid| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, String>("SELECT cancelled_by FROM task WHERE id = $1")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    assert_eq!(by(ids[0]).await, format!("self:{user}"));
    assert_eq!(by(ids[1]).await, format!("admin:{user}"));
}

// ---------------------------------------------------------------- audit export

async fn audit(
    pool: &PgPool,
    resource: &str,
    verdict: &str,
    principal: Option<Uuid>,
    age: Option<Duration>,
) -> i64 {
    sqlx::query_scalar(
        "INSERT INTO authz_audit (principal, verb, resource, verdict, reason, created_at) \
         VALUES ($1, 'invoke', $2, $3, 'r', now() - make_interval(secs => $4)) RETURNING id",
    )
    .bind(principal)
    .bind(resource)
    .bind(verdict)
    .bind(age.map(|a| a.num_seconds() as f64).unwrap_or(0.0))
    .fetch_one(pool)
    .await
    .unwrap()
}

fn row_ids(rows: &[kubeclaw_store::audit::AuditRow]) -> Vec<i64> {
    rows.iter().map(|r| r.id).collect()
}

#[tokio::test]
async fn export_batch_is_ascending_filtered_resumable_and_limited() {
    let (pool, _g) = db().await;
    let u1 = insert_user(&pool, "u1", None, "active").await;
    let u2 = insert_user(&pool, "u2", None, "active").await;
    let t = Duration::hours(1);
    let mut all = Vec::new();
    for i in 0..12i64 {
        let p = if i % 2 == 0 { u1 } else { u2 };
        let res = if i % 3 == 0 { "res:a" } else { "res:b" };
        let verdict = if i % 4 < 2 { "allow" } else { "deny" };
        // created_at = 12 h ago + i h, all older than the 5 s margin
        all.push(
            audit(
                &pool,
                res,
                verdict,
                Some(p),
                Some(Duration::hours(12 - i) + t),
            )
            .await,
        );
    }
    let none = ExportFilters::default();
    let rows = export_batch(&pool, &none, 0, 100).await.unwrap();
    assert_eq!(row_ids(&rows), all, "ascending, everything");
    assert_eq!(
        rows[0].principal_username.as_deref(),
        Some("u1"),
        "the row type is the list route's"
    );
    // limit and after_id resume
    let p1 = export_batch(&pool, &none, 0, 5).await.unwrap();
    let p2 = export_batch(&pool, &none, p1.last().unwrap().id, 5)
        .await
        .unwrap();
    let p3 = export_batch(&pool, &none, p2.last().unwrap().id, 5)
        .await
        .unwrap();
    assert_eq!((p1.len(), p2.len(), p3.len()), (5, 5, 2));
    assert!(
        export_batch(&pool, &none, p3.last().unwrap().id, 5)
            .await
            .unwrap()
            .is_empty(),
        "the first empty batch ends it"
    );
    assert_eq!([row_ids(&p1), row_ids(&p2), row_ids(&p3)].concat(), all);

    // Filters, with a Rust oracle over the full list.
    let want = |f: &dyn Fn(&kubeclaw_store::audit::AuditRow) -> bool| -> Vec<i64> {
        rows.iter().filter(|r| f(r)).map(|r| r.id).collect()
    };
    let f = ExportFilters {
        principal: Some(u1),
        ..Default::default()
    };
    assert_eq!(
        row_ids(&export_batch(&pool, &f, 0, 100).await.unwrap()),
        want(&|r| r.principal == Some(u1))
    );
    let f = ExportFilters {
        verdict: Some("deny".into()),
        ..Default::default()
    };
    assert_eq!(
        row_ids(&export_batch(&pool, &f, 0, 100).await.unwrap()),
        want(&|r| r.verdict == "deny")
    );
    let f = ExportFilters {
        resource: Some("res:a".into()),
        ..Default::default()
    };
    assert_eq!(
        row_ids(&export_batch(&pool, &f, 0, 100).await.unwrap()),
        want(&|r| r.resource == "res:a")
    );
    let since = rows[4].created_at;
    let until = rows[9].created_at;
    let f = ExportFilters {
        since: Some(since),
        until: Some(until),
        ..Default::default()
    };
    assert_eq!(
        row_ids(&export_batch(&pool, &f, 0, 100).await.unwrap()),
        want(&|r| r.created_at >= since && r.created_at < until)
    );
    assert_eq!(
        export_batch(&pool, &f, 0, 100).await.unwrap().len(),
        5,
        "since inclusive, until exclusive"
    );
    let f = ExportFilters {
        principal: Some(u2),
        verdict: Some("allow".into()),
        resource: Some("res:b".into()),
        since: Some(since),
        until: None,
    };
    assert_eq!(
        row_ids(&export_batch(&pool, &f, all[3], 100).await.unwrap()),
        want(&|r| r.principal == Some(u2)
            && r.verdict == "allow"
            && r.resource == "res:b"
            && r.created_at >= since
            && r.id > all[3])
    );
    // a value that looks like SQL is bound
    let f = ExportFilters {
        resource: Some("x' OR 'a'='a".into()),
        ..Default::default()
    };
    assert!(export_batch(&pool, &f, 0, 100).await.unwrap().is_empty());
}

#[tokio::test]
async fn the_export_cutoff_excludes_young_rows_and_keeps_the_prefix_property() {
    let (pool, _g) = db().await;
    // Empty table: cutoff 1, nothing exported.
    assert_eq!(export_cutoff(&pool).await.unwrap(), 1);
    assert!(export_batch(&pool, &ExportFilters::default(), 0, 10)
        .await
        .unwrap()
        .is_empty());

    let old = Duration::minutes(10);
    let a = audit(&pool, "r", "allow", None, Some(old)).await;
    let b = audit(&pool, "r", "allow", None, Some(old)).await;
    // all old: the cutoff is one past the greatest id and everything is exported
    assert_eq!(export_cutoff(&pool).await.unwrap(), b + 1);
    assert_eq!(
        row_ids(
            &export_batch(&pool, &ExportFilters::default(), 0, 10)
                .await
                .unwrap()
        ),
        vec![a, b]
    );

    let young = audit(&pool, "r", "allow", None, None).await; // created now
    let after_young_but_old = audit(&pool, "r", "allow", None, Some(old)).await; // higher id, OLD created_at (committed late)
    assert_eq!(
        export_cutoff(&pool).await.unwrap(),
        young,
        "the smallest id created within the last 5 s"
    );
    let got = row_ids(
        &export_batch(&pool, &ExportFilters::default(), 0, 10)
            .await
            .unwrap(),
    );
    assert_eq!(
        got,
        vec![a, b],
        "the young row AND the higher old-created id are withheld (prefix property)"
    );
    assert!(!got.contains(&after_young_but_old));
    // resuming from the last id received skips nothing once the margin has passed
    sqlx::query("UPDATE authz_audit SET created_at = now() - interval '1 minute' WHERE id = $1")
        .bind(young)
        .execute(&pool)
        .await
        .unwrap();
    let rest = export_batch(&pool, &ExportFilters::default(), b, 10)
        .await
        .unwrap();
    assert_eq!(row_ids(&rest), vec![young, after_young_but_old]);
}

#[tokio::test]
async fn the_cutoff_window_is_bounded_to_the_newest_ten_thousand_ids() {
    let (pool, _g) = db().await;
    sqlx::query("INSERT INTO authz_audit (principal, verb, resource, verdict, reason, created_at) VALUES (NULL, 'invoke', 'old', 'allow', 'r', now() - interval '1 hour')")
        .execute(&pool)
        .await
        .unwrap();
    // 10 005 young rows: the window of the newest 10 000 holds only young rows, so the cutoff is its OLDEST id (conservative).
    sqlx::query("INSERT INTO authz_audit (principal, verb, resource, verdict, reason) SELECT NULL, 'invoke', 'young', 'allow', 'r' FROM generate_series(1, 10005)")
        .execute(&pool)
        .await
        .unwrap();
    let max: i64 = count(&pool, "SELECT max(id) FROM authz_audit").await;
    assert_eq!(export_cutoff(&pool).await.unwrap(), max - 9999);
}

#[tokio::test]
async fn the_export_batch_walks_the_primary_key() {
    let (pool, _g) = db().await;
    sqlx::query("INSERT INTO authz_audit (principal, verb, resource, verdict, reason, created_at) SELECT NULL, 'invoke', 'res' || (g % 50), 'allow', 'r', now() - interval '1 hour' FROM generate_series(1, 30000) g")
        .execute(&pool)
        .await
        .unwrap();
    pool.execute("ANALYZE authz_audit").await.unwrap();
    let f = ExportFilters::default();
    let sql = build_export_batch(&f, 0, 100, 1000).sql().to_string();
    let mut c = pool.acquire().await.unwrap();
    c.execute("SET plan_cache_mode = force_generic_plan")
        .await
        .unwrap();
    c.execute(format!("PREPARE p AS {sql}").as_str())
        .await
        .unwrap();
    let plan: Vec<String> = sqlx::query_scalar("EXPLAIN EXECUTE p(20000, 25000, 1000)")
        .fetch_all(&mut *c)
        .await
        .unwrap();
    let plan = plan.join("\n");
    assert!(plan.contains("authz_audit_pkey"), "{plan}");
    assert!(!plan.contains("Seq Scan on authz_audit"), "{plan}");
    assert!(
        !plan.contains("Sort"),
        "ordered by the index, no sort: {plan}"
    );
}

// ---------------------------------------------------------------- restore marker

#[tokio::test]
async fn restore_hold_follows_the_newest_row_only() {
    let (pool, _g) = db().await;
    let admin = insert_user(&pool, "root", None, "active").await;
    // none = not held; releasing nothing reports false
    assert!(restore_hold(&pool).await.unwrap().is_none());
    assert!(newest_restore_marker(&pool).await.unwrap().is_none());
    assert!(!release_restore_hold(&pool, PrincipalId(admin), 1)
        .await
        .unwrap());

    // an old UNRELEASED row followed by a newer RELEASED one: not held (only the greatest id counts)
    sqlx::query("INSERT INTO kubeclaw_restore (restored_at, dump, released_at) VALUES ('2020-01-01 00:00:00+00', 'old.dump', NULL), ('2020-01-02 00:00:00+00', 'old2.dump', '2020-01-03 00:00:00+00')")
        .execute(&pool)
        .await
        .unwrap();
    assert!(
        restore_hold(&pool).await.unwrap().is_none(),
        "a released newest row holds nothing, whatever older rows say"
    );
    assert!(!release_restore_hold(&pool, PrincipalId(admin), 2)
        .await
        .unwrap());

    // a restore adds a newer row (older timestamps in the dump are never trusted): held
    sqlx::query("INSERT INTO kubeclaw_restore (dump) VALUES ('kubeclaw-1.dump')")
        .execute(&pool)
        .await
        .unwrap();
    let h = restore_hold(&pool).await.unwrap().expect("held");
    assert_eq!(h.dump.as_deref(), Some("kubeclaw-1.dump"));
    assert_eq!(h.id, 3);
    // a repeated restore: the newest row is the one that counts, and one release covers it
    sqlx::query("INSERT INTO kubeclaw_restore (dump) VALUES ('kubeclaw-2.dump')")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        restore_hold(&pool).await.unwrap().unwrap().dump.as_deref(),
        Some("kubeclaw-2.dump")
    );
    // The caller read marker 3 (kubeclaw-1) and a newer restore (4) landed since: releasing 3 must not release the newer hold.
    assert!(
        !release_restore_hold(&pool, PrincipalId(admin), 3)
            .await
            .unwrap(),
        "3 is no longer the newest"
    );
    assert!(
        restore_hold(&pool).await.unwrap().is_some(),
        "the newer hold is untouched"
    );
    // Only the id that was read is released; an older unreleased row (1) cannot be released through it either.
    assert!(!release_restore_hold(&pool, PrincipalId(admin), 1)
        .await
        .unwrap());
    assert!(release_restore_hold(&pool, PrincipalId(admin), 4)
        .await
        .unwrap());
    assert!(
        restore_hold(&pool).await.unwrap().is_none(),
        "one release covers the newest, and older unreleased rows never hold"
    );
    let m = newest_restore_marker(&pool).await.unwrap().unwrap();
    assert_eq!(
        (m.released_by, m.released_at.is_some()),
        (Some(admin), true)
    );
    assert!(
        !release_restore_hold(&pool, PrincipalId(admin), 4)
            .await
            .unwrap(),
        "already released: nothing held"
    );
    // a restore after the release holds again
    sqlx::query("INSERT INTO kubeclaw_restore (dump) VALUES ('kubeclaw-3.dump')")
        .execute(&pool)
        .await
        .unwrap();
    assert!(restore_hold(&pool).await.unwrap().is_some());
}

#[tokio::test]
async fn a_restore_hold_read_error_is_surfaced_so_callers_fail_closed() {
    let (pool, _g) = db().await;
    sqlx::query("DROP TABLE kubeclaw_restore")
        .execute(&pool)
        .await
        .unwrap();
    assert!(restore_hold(&pool).await.is_err());
    assert!(newest_restore_marker(&pool).await.is_err());
    assert!(release_restore_hold(&pool, PrincipalId(Uuid::new_v4()), 1)
        .await
        .is_err());
}

// ---------------------------------------------------------------- registry carries the override

#[tokio::test]
async fn put_and_get_channel_instance_carry_conversation_retention_days() {
    use kubeclaw_store::registry::{
        get_channel_instance, put_channel_instance, ChannelInstancePutOutcome,
    };
    use kubeclaw_store::GroupPolicy;
    let (pool, _g) = db().await;
    sqlx::query(
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features) VALUES ('http', 'registry.example/c@sha256:0000000000000000000000000000000000000000000000000000000000000000', 'brokered', 'none', '{}'::jsonb)",
    )
    .execute(&pool)
    .await
    .unwrap();
    let put = |days: Option<i32>| {
        let pool = pool.clone();
        async move {
            put_channel_instance(
                &pool,
                "i1",
                "http",
                &serde_json::json!({}),
                None,
                None,
                None,
                None,
                None,
                GroupPolicy::DmOnly,
                &Default::default(),
                days,
            )
            .await
            .unwrap()
        }
    };
    assert!(matches!(
        put(Some(30)).await,
        ChannelInstancePutOutcome::Created { .. }
    ));
    assert_eq!(
        get_channel_instance(&pool, "i1")
            .await
            .unwrap()
            .unwrap()
            .conversation_retention_days,
        Some(30)
    );
    match put(Some(0)).await {
        ChannelInstancePutOutcome::Updated {
            previous_conversation_retention_days,
            ..
        } => assert_eq!(previous_conversation_retention_days, Some(30)),
        o => panic!("{o:?}"),
    }
    assert_eq!(
        get_channel_instance(&pool, "i1")
            .await
            .unwrap()
            .unwrap()
            .conversation_retention_days,
        Some(0)
    );
    match put(None).await {
        ChannelInstancePutOutcome::Updated {
            previous_conversation_retention_days,
            ..
        } => assert_eq!(previous_conversation_retention_days, Some(0)),
        o => panic!("{o:?}"),
    }
    let ci = get_channel_instance(&pool, "i1").await.unwrap().unwrap();
    assert_eq!(
        ci.conversation_retention_days, None,
        "a PUT replaces the whole instance: absent = NULL"
    );
    assert!(serde_json::to_value(&ci)
        .unwrap()
        .get("conversation_retention_days")
        .is_none());
    assert_eq!(
        kubeclaw_store::registry::list_channel_instances(&pool)
            .await
            .unwrap()[0]
            .conversation_retention_days,
        None
    );
}

#[tokio::test]
async fn retention_erase_uses_the_locked_effective_days_not_the_selection_time_ones() {
    let (pool, _g) = db().await;
    insert_channel(&pool, "dev", "none").await;
    // The override was set to 0 (keep) after selection: not erased, whatever default the caller carries.
    let kept = aged(&pool, "dev", "kept", 40, true).await;
    sqlx::query("UPDATE channel_instance SET conversation_retention_days = 0 WHERE id = 'dev'")
        .execute(&pool)
        .await
        .unwrap();
    assert!(
        erase_by_id_as(&pool, kept, EraseBy::Retention { default_days: 30 })
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(count(&pool, "SELECT count(*) FROM conversation").await, 1);
    // A default of 0 with no override is keep as well.
    sqlx::query("UPDATE channel_instance SET conversation_retention_days = NULL WHERE id = 'dev'")
        .execute(&pool)
        .await
        .unwrap();
    assert!(
        erase_by_id_as(&pool, kept, EraseBy::Retention { default_days: 0 })
            .await
            .unwrap()
            .is_none()
    );
    // An override longer than the age keeps it; a shorter one erases it and the audit reason names the override's days.
    sqlx::query("UPDATE channel_instance SET conversation_retention_days = 90 WHERE id = 'dev'")
        .execute(&pool)
        .await
        .unwrap();
    assert!(
        erase_by_id_as(&pool, kept, EraseBy::Retention { default_days: 30 })
            .await
            .unwrap()
            .is_none()
    );
    sqlx::query("UPDATE channel_instance SET conversation_retention_days = 20 WHERE id = 'dev'")
        .execute(&pool)
        .await
        .unwrap();
    assert!(
        erase_by_id_as(&pool, kept, EraseBy::Retention { default_days: 90 })
            .await
            .unwrap()
            .is_some()
    );
    let rows = audit_of(&pool, kept).await;
    assert!(
        rows[0]
            .2
            .starts_with("conversation erased by retention policy (idle > 20 days)"),
        "{}",
        rows[0].2
    );
}
