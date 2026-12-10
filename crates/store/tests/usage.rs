//! Usage ledger, daily rollup and usage budgets (docs/specs/2026-12-01-v2-usage-budgets.md section 12, store level).

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use kubeclaw_store::principal_erase::erase_principal_rows;
use kubeclaw_store::retention::{prune_usage_batch, prune_usage_daily_batch};
use kubeclaw_store::usage::*;
use kubeclaw_store::{PrincipalId, ANONYMOUS_PRINCIPAL};
use kubeclaw_test_support::fixtures::{add_member, insert_channel, insert_user};
use sqlx::PgPool;
use std::time::Duration;
use uuid::Uuid;

const DAY: Duration = Duration::from_secs(86_400);

fn at(y: i32, m: u32, d: u32, h: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(y, m, d, h, 0, 0).unwrap()
}

fn row(
    principal: Uuid,
    channel: Option<&str>,
    model: &str,
    source: Source,
    tokens: [i64; 4],
    cost: Option<i64>,
) -> Row {
    Row {
        principal,
        channel_instance_id: channel.map(str::to_string),
        conversation_id: None,
        turn_id: None,
        agent_run_id: None,
        source,
        via: None,
        model: model.to_string(),
        input_tokens: tokens[0],
        cache_creation_tokens: tokens[1],
        cache_read_tokens: tokens[2],
        output_tokens: tokens[3],
        cost_microusd: cost,
    }
}

async fn count(pool: &PgPool, sql: &str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

#[tokio::test]
async fn record_writes_ledger_and_adds_into_the_rollup() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let u = insert_user(&pool, "alice", None, "active").await;
    let t = at(2026, 12, 1, 10);
    record_at(
        &pool,
        &row(u, None, "m", Source::Turn, [10, 2, 100, 5], Some(70)),
        Some(t),
    )
    .await
    .unwrap();
    record_at(
        &pool,
        &row(u, None, "m", Source::Turn, [1, 1, 1, 1], None),
        Some(t),
    )
    .await
    .unwrap();
    record_at(
        &pool,
        &row(u, None, "m", Source::Agent, [3, 0, 0, 3], Some(5)),
        Some(t),
    )
    .await
    .unwrap();
    assert_eq!(count(&pool, "SELECT count(*) FROM llm_usage").await, 3);
    assert_eq!(
        count(&pool, "SELECT count(*) FROM llm_usage_daily").await,
        2
    );
    let (calls, unpriced, i, cc, cr, o, cost): (i64, i64, i64, i64, i64, i64, i64) = sqlx::query_as(
        "SELECT calls, unpriced_calls, input_tokens, cache_creation_tokens, cache_read_tokens, output_tokens, cost_microusd \
         FROM llm_usage_daily WHERE source = 'turn'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        (calls, unpriced, i, cc, cr, o, cost),
        (2, 1, 11, 3, 101, 6, 70)
    );
    let day: NaiveDate = sqlx::query_scalar("SELECT DISTINCT day FROM llm_usage_daily")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(day, NaiveDate::from_ymd_opt(2026, 12, 1).unwrap());
    // a call shortly before UTC midnight lands on that UTC day, a channel call in its own rollup row
    record_at(
        &pool,
        &row(u, Some("c1x"), "m", Source::Turn, [1, 0, 0, 1], Some(1)),
        Some(at(2026, 12, 1, 23)),
    )
    .await
    .unwrap();
    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM llm_usage_daily WHERE channel_key = 'c1x' AND day = '2026-12-01'"
        )
        .await,
        1
    );
}

#[tokio::test]
async fn concurrent_records_sum_exactly() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let u = insert_user(&pool, "alice", None, "active").await;
    let mut hs = Vec::new();
    for _ in 0..20 {
        let p = pool.clone();
        hs.push(tokio::spawn(async move {
            record(
                &p,
                &row(u, None, "m", Source::Gateway, [7, 1, 3, 2], Some(11)),
            )
            .await
            .unwrap();
        }));
    }
    for h in hs {
        h.await.unwrap();
    }
    assert_eq!(count(&pool, "SELECT count(*) FROM llm_usage").await, 20);
    let (calls, i, cc, cr, o, cost): (i64, i64, i64, i64, i64, i64) = sqlx::query_as(
        "SELECT sum(calls)::bigint, sum(input_tokens)::bigint, sum(cache_creation_tokens)::bigint, sum(cache_read_tokens)::bigint, \
                sum(output_tokens)::bigint, sum(cost_microusd)::bigint FROM llm_usage_daily",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((calls, i, cc, cr, o, cost), (20, 140, 20, 60, 40, 220));
    // a UTC midnight crossing by the concurrent writers cannot split the sum into a wrong total
    assert_eq!(
        count(&pool, "SELECT sum(calls)::bigint FROM llm_usage_daily").await,
        20
    );
}

#[tokio::test]
async fn anonymous_principal_is_recorded_and_channel_budgeted() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "c1", "none").await;
    record(
        &pool,
        &row(
            ANONYMOUS_PRINCIPAL,
            Some("c1"),
            "m",
            Source::Turn,
            [4, 0, 0, 4],
            Some(9),
        ),
    )
    .await
    .unwrap();
    assert_eq!(count(&pool, "SELECT count(*) FROM llm_usage WHERE principal = '00000000-0000-0000-0000-000000000001'").await, 1);
    let now = Utc::now();
    put_budget(
        &pool,
        &BudgetSubject::ChannelInstance("c1".into()),
        Metric::Tokens,
        Period::Day,
        8,
    )
    .await
    .unwrap();
    let ex = check_budgets(&pool, ANONYMOUS_PRINCIPAL, Some("c1"), now)
        .await
        .unwrap()
        .expect("channel budget exhausted");
    assert_eq!(
        (ex.subject_kind, ex.subject_label.as_str()),
        (SubjectKind::ChannelInstance, "c1")
    );
    // without the channel instance on the call the channel budget does not apply
    assert!(check_budgets(&pool, ANONYMOUS_PRINCIPAL, None, now)
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn budget_check_user_tokens_exclude_cache_read_and_boundaries() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let u = insert_user(&pool, "alice", None, "active").await;
    let other = insert_user(&pool, "bob", None, "active").await;
    let subj = BudgetSubject::User("alice".into());
    // Dec 31 (late) and Jan 1 (early)
    record_at(
        &pool,
        &row(
            u,
            None,
            "m",
            Source::Turn,
            [100, 20, 1_000_000, 30],
            Some(5),
        ),
        Some(at(2026, 12, 31, 23)),
    )
    .await
    .unwrap();
    record_at(
        &pool,
        &row(u, None, "m", Source::Turn, [10, 0, 5_000, 5], None),
        Some(at(2027, 1, 1, 1)),
    )
    .await
    .unwrap();
    record_at(
        &pool,
        &row(other, None, "m", Source::Turn, [999, 0, 0, 999], Some(999)),
        Some(at(2027, 1, 1, 1)),
    )
    .await
    .unwrap();
    put_budget(&pool, &subj, Metric::Tokens, Period::Month, 150)
        .await
        .unwrap();
    put_budget(&pool, &subj, Metric::Tokens, Period::Day, 15)
        .await
        .unwrap();

    // Dec 31: month spent = 150 (cache_read excluded) >= 150: exhausted (month); day = 150 >= 15: the day budget is reported first
    let ex = check_budgets(&pool, u, None, at(2026, 12, 31, 23))
        .await
        .unwrap()
        .unwrap();
    assert_eq!((ex.period, ex.spent, ex.limit), (Period::Day, 150, 15));
    assert_eq!(ex.resets_at, at(2027, 1, 1, 0));
    // Jan 1: the day total is 15 >= 15 (exhausted); the month restarted: 15 < 150
    let ex = check_budgets(&pool, u, None, at(2027, 1, 1, 12))
        .await
        .unwrap()
        .unwrap();
    assert_eq!((ex.period, ex.spent), (Period::Day, 15));
    // Jan 2: nothing spent today and in the month 15 < 150
    assert!(check_budgets(&pool, u, None, at(2027, 1, 2, 0))
        .await
        .unwrap()
        .is_none());
    // Dec 31 with only the month budget: exhausted, resets on the first of the next month
    delete_budget(&pool, &subj, Metric::Tokens, Period::Day)
        .await
        .unwrap();
    let ex = check_budgets(&pool, u, None, at(2026, 12, 31, 23))
        .await
        .unwrap()
        .unwrap();
    assert_eq!((ex.period, ex.spent), (Period::Month, 150));
    assert_eq!(ex.resets_at, at(2027, 1, 1, 0));
    // a month earlier than any usage
    assert!(check_budgets(&pool, u, None, at(2026, 11, 30, 23))
        .await
        .unwrap()
        .is_none());
    // an unrelated user is not affected
    let carol = insert_user(&pool, "carol", None, "active").await;
    assert!(check_budgets(&pool, carol, None, at(2026, 12, 31, 23))
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn cost_budget_counts_unpriced_as_zero_and_reports_them() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let u = insert_user(&pool, "alice", None, "active").await;
    let t = at(2026, 12, 10, 8);
    record_at(
        &pool,
        &row(u, None, "m", Source::Turn, [1, 0, 0, 1], Some(40)),
        Some(t),
    )
    .await
    .unwrap();
    record_at(
        &pool,
        &row(u, None, "x", Source::Turn, [1, 0, 0, 1], None),
        Some(t),
    )
    .await
    .unwrap();
    record_at(
        &pool,
        &row(u, None, "x", Source::Turn, [1, 0, 0, 1], None),
        Some(t),
    )
    .await
    .unwrap();
    let subj = BudgetSubject::User("alice".into());
    put_budget(&pool, &subj, Metric::CostUsd, Period::Day, 41)
        .await
        .unwrap();
    assert!(check_budgets(&pool, u, None, t).await.unwrap().is_none());
    let b = budget_with_spend(&pool, &subj, Metric::CostUsd, Period::Day, t)
        .await
        .unwrap()
        .unwrap();
    assert_eq!((b.spent, b.unpriced_calls, b.limit), (40, 2, 41));
    put_budget(&pool, &subj, Metric::CostUsd, Period::Day, 40)
        .await
        .unwrap();
    assert!(check_budgets(&pool, u, None, t).await.unwrap().is_some());
}

#[tokio::test]
async fn group_budget_sums_current_members_and_reports_first_by_name() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let a = insert_user(&pool, "alice", None, "active").await;
    let b = insert_user(&pool, "bob", None, "active").await;
    let c = insert_user(&pool, "carol", None, "active").await;
    add_member(&pool, a, "eng", "manual").await;
    add_member(&pool, b, "eng", "manual").await;
    add_member(&pool, a, "alpha", "manual").await;
    let t = at(2026, 12, 5, 9);
    record_at(
        &pool,
        &row(a, None, "m", Source::Turn, [30, 0, 0, 30], Some(1)),
        Some(t),
    )
    .await
    .unwrap();
    record_at(
        &pool,
        &row(b, None, "m", Source::Turn, [20, 0, 0, 20], Some(1)),
        Some(t),
    )
    .await
    .unwrap();
    record_at(
        &pool,
        &row(c, None, "m", Source::Turn, [500, 0, 0, 500], Some(1)),
        Some(t),
    )
    .await
    .unwrap();
    for g in ["eng", "alpha"] {
        put_budget(
            &pool,
            &BudgetSubject::Group(g.into()),
            Metric::Tokens,
            Period::Month,
            100,
        )
        .await
        .unwrap();
    }
    // eng: alice 60 + bob 40 = 100 >= 100 (exhausted); alpha: alice 60 < 100
    let ex = check_budgets(&pool, b, None, t).await.unwrap().unwrap();
    assert_eq!(
        (ex.subject_kind, ex.subject_label.as_str(), ex.spent),
        (SubjectKind::Group, "eng", 100)
    );
    // carol is in no group: no group budget applies
    assert!(check_budgets(&pool, c, None, t).await.unwrap().is_none());
    // membership change moves history: bob leaves eng, eng spent = 60 < 100
    sqlx::query("DELETE FROM group_member WHERE user_id = $1")
        .bind(b)
        .execute(&pool)
        .await
        .unwrap();
    assert!(check_budgets(&pool, a, None, t).await.unwrap().is_none());
    // carol joins eng: her history counts
    add_member(&pool, c, "eng", "manual").await;
    let ex = check_budgets(&pool, a, None, t).await.unwrap().unwrap();
    assert_eq!(ex.subject_label, "eng");
    // ordering: both alpha and eng exhausted -> alpha (name order)
    put_budget(
        &pool,
        &BudgetSubject::Group("alpha".into()),
        Metric::Tokens,
        Period::Month,
        60,
    )
    .await
    .unwrap();
    let ex = check_budgets(&pool, a, None, t).await.unwrap().unwrap();
    assert_eq!(ex.subject_label, "alpha");
    // a user budget outranks a group budget
    put_budget(
        &pool,
        &BudgetSubject::User("alice".into()),
        Metric::Tokens,
        Period::Month,
        10,
    )
    .await
    .unwrap();
    let ex = check_budgets(&pool, a, None, t).await.unwrap().unwrap();
    assert_eq!(
        (ex.subject_kind, ex.subject_label.as_str()),
        (SubjectKind::User, "alice")
    );
}

#[tokio::test]
async fn channel_budget_applies_only_with_a_channel_instance() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "c1", "none").await;
    insert_channel(&pool, "c2", "none").await;
    let a = insert_user(&pool, "alice", None, "active").await;
    let b = insert_user(&pool, "bob", None, "active").await;
    let t = at(2026, 12, 5, 9);
    record_at(
        &pool,
        &row(a, Some("c1"), "m", Source::Turn, [40, 0, 0, 40], Some(1)),
        Some(t),
    )
    .await
    .unwrap();
    record_at(
        &pool,
        &row(b, Some("c1"), "m", Source::Gateway, [10, 0, 0, 10], Some(1)),
        Some(t),
    )
    .await
    .unwrap();
    record_at(
        &pool,
        &row(a, None, "m", Source::Gateway, [1000, 0, 0, 0], Some(1)),
        Some(t),
    )
    .await
    .unwrap();
    put_budget(
        &pool,
        &BudgetSubject::ChannelInstance("c1".into()),
        Metric::Tokens,
        Period::Day,
        100,
    )
    .await
    .unwrap();
    put_budget(
        &pool,
        &BudgetSubject::ChannelInstance("c2".into()),
        Metric::Tokens,
        Period::Day,
        1,
    )
    .await
    .unwrap();
    let ex = check_budgets(&pool, a, Some("c1"), t)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (ex.subject_kind, ex.spent),
        (SubjectKind::ChannelInstance, 100)
    );
    assert!(check_budgets(&pool, a, None, t).await.unwrap().is_none());
    assert!(check_budgets(&pool, a, Some("c2"), t)
        .await
        .unwrap()
        .is_none());
    assert!(check_budgets(&pool, a, Some("c1"), at(2026, 12, 6, 0))
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn budgets_crud_constraints_and_cascades() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "c1", "none").await;
    let a = insert_user(&pool, "alice", None, "active").await;
    add_member(&pool, a, "eng", "manual").await;
    let u = BudgetSubject::User("alice".into());
    assert_eq!(
        put_budget(&pool, &u, Metric::Tokens, Period::Day, 10)
            .await
            .unwrap(),
        PutBudgetOutcome::Created
    );
    assert_eq!(
        put_budget(&pool, &u, Metric::Tokens, Period::Day, 20)
            .await
            .unwrap(),
        PutBudgetOutcome::Updated
    );
    // by id too, same budget
    assert_eq!(
        put_budget(
            &pool,
            &BudgetSubject::User(a.to_string()),
            Metric::Tokens,
            Period::Day,
            30
        )
        .await
        .unwrap(),
        PutBudgetOutcome::Updated
    );
    assert_eq!(
        put_budget(&pool, &u, Metric::Tokens, Period::Month, 10)
            .await
            .unwrap(),
        PutBudgetOutcome::Created
    );
    assert_eq!(
        put_budget(&pool, &u, Metric::CostUsd, Period::Day, 10)
            .await
            .unwrap(),
        PutBudgetOutcome::Created
    );
    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM usage_budget WHERE user_id IS NOT NULL"
        )
        .await,
        3
    );
    let now = at(2026, 12, 5, 9);
    let b = budget_with_spend(&pool, &u, Metric::Tokens, Period::Day, now)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (b.limit, b.spent, b.subject_label.as_str(), b.resets_at),
        (30, 0, "alice", at(2026, 12, 6, 0))
    );
    assert!(
        budget_with_spend(&pool, &u, Metric::CostUsd, Period::Month, now)
            .await
            .unwrap()
            .is_none()
    );
    // unknown subjects
    for s in [
        BudgetSubject::User("nobody".into()),
        BudgetSubject::Group("nogroup".into()),
        BudgetSubject::ChannelInstance("noc".into()),
    ] {
        assert_eq!(
            put_budget(&pool, &s, Metric::Tokens, Period::Day, 1)
                .await
                .unwrap(),
            PutBudgetOutcome::SubjectNotFound
        );
        assert!(!delete_budget(&pool, &s, Metric::Tokens, Period::Day)
            .await
            .unwrap());
    }
    // the limit CHECK
    assert!(put_budget(&pool, &u, Metric::Tokens, Period::Day, 0)
        .await
        .is_err());
    // the subject-shape and unique constraints at the table level
    assert!(sqlx::query("INSERT INTO usage_budget (subject_kind, metric, period, limit_value) VALUES ('user', 'tokens', 'day', 1)")
        .execute(&pool)
        .await
        .is_err());
    assert!(sqlx::query(
        "INSERT INTO usage_budget (subject_kind, user_id, metric, period, limit_value) VALUES ('user', $1, 'tokens', 'day', 1)"
    )
    .bind(a)
    .execute(&pool)
    .await
    .is_err());
    // group and channel budgets: unique per (subject, metric, period); listing order and labels
    let g = BudgetSubject::Group("eng".into());
    let c = BudgetSubject::ChannelInstance("c1".into());
    assert_eq!(
        put_budget(&pool, &g, Metric::Tokens, Period::Month, 5)
            .await
            .unwrap(),
        PutBudgetOutcome::Created
    );
    assert_eq!(
        put_budget(&pool, &g, Metric::Tokens, Period::Month, 6)
            .await
            .unwrap(),
        PutBudgetOutcome::Updated
    );
    assert_eq!(
        put_budget(&pool, &c, Metric::CostUsd, Period::Month, 5)
            .await
            .unwrap(),
        PutBudgetOutcome::Created
    );
    assert_eq!(
        put_budget(&pool, &c, Metric::CostUsd, Period::Month, 6)
            .await
            .unwrap(),
        PutBudgetOutcome::Updated
    );
    let all = budgets_with_spend(&pool, now).await.unwrap();
    let kinds: Vec<_> = all
        .iter()
        .map(|b| (b.subject_kind, b.subject_label.clone()))
        .collect();
    assert_eq!(all.len(), 5);
    assert_eq!(kinds[0].0, SubjectKind::User);
    assert_eq!(kinds[3], (SubjectKind::Group, "eng".to_string()));
    assert_eq!(kinds[4], (SubjectKind::ChannelInstance, "c1".to_string()));
    // cascades: deleting the group and the channel instance removes their budgets
    sqlx::query(r#"DELETE FROM "group" WHERE name = 'eng'"#)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM channel_instance WHERE id = 'c1'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM usage_budget WHERE user_id IS NULL"
        )
        .await,
        0
    );
    // delete
    assert!(delete_budget(&pool, &u, Metric::Tokens, Period::Day)
        .await
        .unwrap());
    assert!(!delete_budget(&pool, &u, Metric::Tokens, Period::Day)
        .await
        .unwrap());
    // user delete cascades its budgets
    sqlx::query(r#"DELETE FROM "user" WHERE id = $1"#)
        .bind(a)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(count(&pool, "SELECT count(*) FROM usage_budget").await, 0);
}

#[tokio::test]
async fn reports_by_every_group_by_and_filters() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "c1", "none").await;
    let a = insert_user(&pool, "alice", None, "active").await;
    let b = insert_user(&pool, "bob", None, "active").await;
    add_member(&pool, a, "eng", "manual").await;
    add_member(&pool, a, "ops", "manual").await;
    let d1 = at(2026, 12, 1, 10);
    let d2 = at(2026, 12, 2, 10);
    record_at(
        &pool,
        &row(a, Some("c1"), "m1", Source::Turn, [10, 1, 7, 4], Some(100)),
        Some(d1),
    )
    .await
    .unwrap();
    record_at(
        &pool,
        &row(a, None, "m2", Source::Gateway, [20, 0, 0, 10], None),
        Some(d2),
    )
    .await
    .unwrap();
    record_at(
        &pool,
        &row(b, None, "m1", Source::Turn, [1, 0, 0, 1], Some(5)),
        Some(d2),
    )
    .await
    .unwrap();
    record_at(
        &pool,
        &row(
            ANONYMOUS_PRINCIPAL,
            Some("c1"),
            "m1",
            Source::Turn,
            [2, 0, 0, 2],
            Some(3),
        ),
        Some(d2),
    )
    .await
    .unwrap();
    let from = NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();
    let to = NaiveDate::from_ymd_opt(2026, 12, 2).unwrap();
    let f = ReportFilters::default();
    let keys = |rows: &[ReportRow]| rows.iter().map(|r| r.key.clone()).collect::<Vec<_>>();

    let r = report(&pool, from, to, GroupBy::User, &f).await.unwrap();
    // the anonymous principal is a seeded user row (migration 0010), so it reports as "anonymous"
    assert_eq!(keys(&r), ["alice", "anonymous", "bob"]);
    let alice = &r[0];
    assert_eq!(
        (
            alice.tokens,
            alice.input_tokens,
            alice.cache_creation_tokens,
            alice.cache_read_tokens,
            alice.output_tokens
        ),
        (45, 30, 1, 7, 14)
    );
    assert_eq!(
        (alice.cost_microusd, alice.calls, alice.unpriced_calls),
        (100, 2, 1)
    );
    // groups overlap and omit users in no group
    let r = report(&pool, from, to, GroupBy::Group, &f).await.unwrap();
    assert_eq!(keys(&r), ["eng", "ops"]);
    assert_eq!(r[0].tokens, 45);
    assert_eq!(r[1].tokens, 45);
    let r = report(&pool, from, to, GroupBy::ChannelInstance, &f)
        .await
        .unwrap();
    assert_eq!(keys(&r), ["", "c1"]);
    let r = report(&pool, from, to, GroupBy::Model, &f).await.unwrap();
    assert_eq!(keys(&r), ["m2", "m1"].map(String::from));
    let r = report(&pool, from, to, GroupBy::Day, &f).await.unwrap();
    assert_eq!(keys(&r), ["2026-12-01", "2026-12-02"]);
    let r = report(&pool, from, to, GroupBy::Source, &f).await.unwrap();
    assert_eq!(keys(&r), ["gateway", "turn"]);
    // range and filters
    let r = report(&pool, to, to, GroupBy::Model, &f).await.unwrap();
    assert_eq!(r.iter().map(|r| r.calls).sum::<i64>(), 3);
    let fu = ReportFilters {
        user: Some("alice".into()),
        ..Default::default()
    };
    assert_eq!(
        report(&pool, from, to, GroupBy::Model, &fu)
            .await
            .unwrap()
            .len(),
        2
    );
    let fg = ReportFilters {
        group: Some("ops".into()),
        model: Some("m1".into()),
        ..Default::default()
    };
    let r = report(&pool, from, to, GroupBy::User, &fg).await.unwrap();
    assert_eq!((keys(&r), r[0].calls), (vec!["alice".to_string()], 1));
    let fc = ReportFilters {
        channel_instance: Some("c1".into()),
        source: Some("turn".into()),
        ..Default::default()
    };
    assert_eq!(
        report(&pool, from, to, GroupBy::User, &fc)
            .await
            .unwrap()
            .len(),
        2
    );
}

#[tokio::test]
async fn calls_page_newest_first_with_a_keyset_cursor() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let a = insert_user(&pool, "alice", None, "active").await;
    let b = insert_user(&pool, "bob", None, "active").await;
    let t = at(2026, 12, 1, 10);
    // five rows, two sharing one timestamp
    for (i, (u, ts)) in [
        (a, t),
        (a, t),
        (b, t),
        (a, at(2026, 12, 1, 11)),
        (a, at(2026, 12, 1, 12)),
    ]
    .into_iter()
    .enumerate()
    {
        record_at(
            &pool,
            &row(u, None, "m", Source::Turn, [i as i64 + 1, 0, 0, 0], Some(1)),
            Some(ts),
        )
        .await
        .unwrap();
    }
    let f = CallsFilters::default();
    let p1 = calls(&pool, &f, None, 2).await.unwrap();
    let p2 = calls(&pool, &f, p1.next, 2).await.unwrap();
    let p3 = calls(&pool, &f, p2.next, 2).await.unwrap();
    assert_eq!((p1.rows.len(), p2.rows.len(), p3.rows.len()), (2, 2, 1));
    assert!(p3.next.is_none());
    let seen: Vec<i64> = [p1.rows, p2.rows, p3.rows]
        .concat()
        .iter()
        .map(|r| r.input_tokens)
        .collect();
    assert_eq!(seen, [5, 4, 3, 2, 1]);
    let fb = CallsFilters {
        user: Some("bob".into()),
        ..Default::default()
    };
    let r = calls(&pool, &fb, None, 100).await.unwrap().rows;
    assert_eq!((r.len(), r[0].username.as_deref()), (1, Some("bob")));
    let fw = CallsFilters {
        from: Some(at(2026, 12, 1, 11)),
        to: Some(at(2026, 12, 1, 12)),
        ..Default::default()
    };
    assert_eq!(calls(&pool, &fw, None, 100).await.unwrap().rows.len(), 1);
}

#[tokio::test]
async fn retention_batches_delete_by_class_honouring_the_cutoff() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let a = insert_user(&pool, "alice", None, "active").await;
    let now = Utc::now();
    for days in [100i64, 95, 10, 1] {
        record_at(
            &pool,
            &row(a, None, "m", Source::Turn, [1, 0, 0, 1], Some(1)),
            Some(now - chrono::Duration::days(days)),
        )
        .await
        .unwrap();
    }
    assert_eq!(
        count(&pool, "SELECT count(*) FROM llm_usage_daily").await,
        4
    );
    // ledger: older than 90 days, in batches
    assert_eq!(prune_usage_batch(&pool, 90 * DAY, 1).await.unwrap(), 1);
    assert_eq!(prune_usage_batch(&pool, 90 * DAY, 10).await.unwrap(), 1);
    assert_eq!(prune_usage_batch(&pool, 90 * DAY, 10).await.unwrap(), 0);
    assert_eq!(count(&pool, "SELECT count(*) FROM llm_usage").await, 2);
    // the rollup is independent of the ledger class
    assert_eq!(
        count(&pool, "SELECT count(*) FROM llm_usage_daily").await,
        4
    );
    assert_eq!(
        prune_usage_daily_batch(&pool, 90 * DAY, 1).await.unwrap(),
        1
    );
    assert_eq!(
        prune_usage_daily_batch(&pool, 90 * DAY, 10).await.unwrap(),
        1
    );
    assert_eq!(
        prune_usage_daily_batch(&pool, 90 * DAY, 10).await.unwrap(),
        0
    );
    assert_eq!(
        count(&pool, "SELECT count(*) FROM llm_usage_daily").await,
        2
    );
    // a longer window keeps the 10-day-old rows, a shorter one removes them
    assert_eq!(
        prune_usage_daily_batch(&pool, 5 * DAY, 10).await.unwrap(),
        1
    );
    assert_eq!(prune_usage_batch(&pool, 5 * DAY, 10).await.unwrap(), 1);
    assert_eq!(count(&pool, "SELECT count(*) FROM llm_usage").await, 1);
}

#[tokio::test]
async fn erase_removes_usage_and_user_budgets_and_keeps_the_tombstone() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let victim = insert_user(&pool, "victim", None, "disabled").await;
    let other = insert_user(&pool, "other", None, "active").await;
    add_member(&pool, victim, "eng", "manual").await;
    let t = at(2026, 12, 1, 10);
    record_at(
        &pool,
        &row(victim, None, "m", Source::Turn, [5, 0, 0, 5], Some(1)),
        Some(t),
    )
    .await
    .unwrap();
    record_at(
        &pool,
        &row(victim, None, "m", Source::Agent, [5, 0, 0, 5], Some(1)),
        Some(t),
    )
    .await
    .unwrap();
    record_at(
        &pool,
        &row(other, None, "m", Source::Turn, [5, 0, 0, 5], Some(1)),
        Some(t),
    )
    .await
    .unwrap();
    put_budget(
        &pool,
        &BudgetSubject::User("victim".into()),
        Metric::Tokens,
        Period::Day,
        10,
    )
    .await
    .unwrap();
    put_budget(
        &pool,
        &BudgetSubject::User("other".into()),
        Metric::Tokens,
        Period::Day,
        10,
    )
    .await
    .unwrap();
    put_budget(
        &pool,
        &BudgetSubject::Group("eng".into()),
        Metric::Tokens,
        Period::Day,
        10,
    )
    .await
    .unwrap();
    let c = erase_principal_rows(&pool, victim, PrincipalId(other), "admin")
        .await
        .unwrap();
    assert_eq!(
        c.usage_rows_removed, 4,
        "two ledger rows and two rollup rows"
    );
    assert!(c.erased_something());
    let n = |sql: &'static str| {
        let pool = pool.clone();
        async move { count(&pool, sql).await }
    };
    assert_eq!(n("SELECT count(*) FROM llm_usage").await, 1);
    assert_eq!(n("SELECT count(*) FROM llm_usage_daily").await, 1);
    assert_eq!(
        n("SELECT count(*) FROM usage_budget WHERE user_id IS NOT NULL").await,
        1
    );
    assert_eq!(
        n("SELECT count(*) FROM usage_budget WHERE group_id IS NOT NULL").await,
        1
    );
    assert_eq!(
        n(r#"SELECT count(*) FROM "user" WHERE username = 'victim' AND status = 'disabled'"#).await,
        1
    );
    let again = erase_principal_rows(&pool, victim, PrincipalId(other), "admin")
        .await
        .unwrap();
    assert_eq!(again.usage_rows_removed, 0);
}

/// The budget check must reach `llm_usage_daily` through its principal/channel indexes, not scan every principal's rollup rows.
/// Seqscans are disabled for the plan so the tiny seeded table cannot hide a non-indexable predicate. (At this size the channel
/// probe may use the day-first primary key with `channel_key` as an index condition; either is an indexed predicate.)
#[tokio::test]
async fn budget_check_plan_uses_the_principal_and_channel_indexes() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let u = insert_user(&pool, "alice", None, "active").await;
    insert_channel(&pool, "c1", "none").await;
    add_member(&pool, u, "eng", "manual").await;
    let t = at(2026, 12, 5, 9);
    record_at(
        &pool,
        &row(u, Some("c1"), "m", Source::Turn, [1, 0, 0, 1], Some(1)),
        Some(t),
    )
    .await
    .unwrap();
    put_budget(
        &pool,
        &BudgetSubject::User("alice".into()),
        Metric::Tokens,
        Period::Day,
        1_000,
    )
    .await
    .unwrap();
    put_budget(
        &pool,
        &BudgetSubject::Group("eng".into()),
        Metric::Tokens,
        Period::Day,
        1_000,
    )
    .await
    .unwrap();
    put_budget(
        &pool,
        &BudgetSubject::ChannelInstance("c1".into()),
        Metric::Tokens,
        Period::Day,
        1_000,
    )
    .await
    .unwrap();
    // Bulk-seed other principals and channels so the planner has a reason to prefer the secondary indexes over the primary key.
    sqlx::query(
        "INSERT INTO llm_usage_daily (day, principal, channel_key, model, source, calls, input_tokens) \
         SELECT DATE '2026-11-01' + (d % 30), gen_random_uuid(), 'other-' || (g % 50), 'm', 'turn', 1, 1 \
         FROM generate_series(1, 400) g, generate_series(0, 9) d",
    )
    .execute(&pool)
    .await
    .unwrap();
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("ANALYZE llm_usage_daily")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("SET LOCAL enable_seqscan = off")
        .execute(&mut *tx)
        .await
        .unwrap();
    let plan: Vec<String> = sqlx::query_scalar(&format!("EXPLAIN {}", check_budgets_sql()))
        .bind(t.date_naive())
        .bind(u)
        .bind(Some("c1"))
        .fetch_all(&mut *tx)
        .await
        .unwrap();
    let plan = plan.join("\n");
    // The point is that the subject predicates are index conditions (not a Filter over every principal's rows); the group branch
    // joins through group_member and its shape depends on statistics, so only the user and channel branches are pinned.
    let index_conds: Vec<&str> = plan.lines().filter(|l| l.contains("Index Cond")).collect();
    assert!(
        index_conds
            .iter()
            .any(|l| l.contains("principal = b.user_id")),
        "user branch must probe the rollup by principal:\n{plan}"
    );
    assert!(
        index_conds
            .iter()
            .any(|l| l.contains("channel_key = b.channel_instance_id")),
        "channel branch must probe the rollup by channel_key:\n{plan}"
    );
    assert!(
        plan.contains("llm_usage_daily_channel_day"),
        "channel branch must use the partial index llm_usage_daily_channel_day:\n{plan}"
    );
    assert!(
        plan.contains("llm_usage_daily_principal_day"),
        "user branch must use llm_usage_daily_principal_day:\n{plan}"
    );
}

#[tokio::test]
async fn applicable_budgets_lists_every_budget_of_the_user_and_channel_with_spend_exhausted_or_not()
{
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "c1", "none").await;
    insert_channel(&pool, "c2", "none").await;
    insert_user(&pool, "bob", None, "active").await;
    let u = insert_user(&pool, "alice", None, "active").await;
    record(
        &pool,
        &row(u, Some("c1"), "m", Source::Turn, [4, 0, 0, 4], Some(9)),
    )
    .await
    .unwrap();
    let now = Utc::now();
    for (subject, metric, period, limit) in [
        (
            BudgetSubject::User("alice".into()),
            Metric::Tokens,
            Period::Month,
            1000,
        ),
        (
            BudgetSubject::User("alice".into()),
            Metric::Tokens,
            Period::Day,
            8,
        ),
        (
            BudgetSubject::User("bob".into()),
            Metric::Tokens,
            Period::Day,
            1,
        ),
        (
            BudgetSubject::ChannelInstance("c1".into()),
            Metric::CostUsd,
            Period::Day,
            100,
        ),
        (
            BudgetSubject::ChannelInstance("c2".into()),
            Metric::Tokens,
            Period::Day,
            1,
        ),
    ] {
        put_budget(&pool, &subject, metric, period, limit)
            .await
            .unwrap();
    }
    let got = applicable_budgets(&pool, u, Some("c1"), now).await.unwrap();
    let seen: Vec<_> = got
        .iter()
        .map(|b| {
            (
                b.subject_kind,
                b.subject_label.as_str(),
                b.period,
                b.spent,
                b.limit,
            )
        })
        .collect();
    assert_eq!(
        seen,
        [
            (SubjectKind::User, "alice", Period::Day, 8, 8),
            (SubjectKind::User, "alice", Period::Month, 8, 1000),
            (SubjectKind::ChannelInstance, "c1", Period::Day, 9, 100),
        ],
        "user budgets (day first), then the call's channel; nobody else's; below the limit as well as at it"
    );
    let no_channel = applicable_budgets(&pool, u, None, now).await.unwrap();
    assert_eq!(no_channel.len(), 2);
}
