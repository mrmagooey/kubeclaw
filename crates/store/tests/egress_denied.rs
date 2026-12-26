//! `egress::denied_for_job` (docs/specs/2026-12-09-v2-egress-visibility.md V8): the per-job summary a failed tool call is tagged with.
use kubeclaw_store::egress::{denied_for_job, ingest, register_live_workload, NewEvent, Workload};
use kubeclaw_test_support::fixtures::insert_user;
use sqlx::PgPool;
use uuid::Uuid;

fn ev(job: Uuid, user: Uuid, dest: &str, reason: &str, count: i64) -> NewEvent {
    NewEvent {
        source: "broker",
        entry: "web".into(),
        dest: dest.into(),
        reason: reason.into(),
        workload: Some(job.to_string()),
        principal: Some(user),
        turn: Some("t1".into()),
        at: chrono::Utc::now(),
        count,
    }
}

async fn registered(pool: &PgPool) -> (Uuid, Uuid) {
    let user = insert_user(
        pool,
        &format!("u{}", Uuid::new_v4().simple()),
        None,
        "active",
    )
    .await;
    let job = Uuid::new_v4();
    register_live_workload(
        pool,
        &Workload {
            job_id: job,
            principal: user,
            turn_id: Some("t1".into()),
            call_id: None,
            tool: Some("fetch".into()),
            task_id: None,
            agent_run_id: None,
        },
    )
    .await
    .unwrap();
    (job, user)
}

#[tokio::test]
async fn denied_for_job_sums_counts_and_returns_top_five_non_fold_items() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (job, user) = registered(&pool).await;
    let (other, other_user) = registered(&pool).await;
    let mut evs: Vec<NewEvent> = (1..=7)
        .map(|i| ev(job, user, &format!("d{i}.example:443"), "not_admitted", i))
        .collect();
    evs.push(ev(
        other,
        other_user,
        "elsewhere.example:443",
        "deny_list",
        100,
    ));
    ingest(&pool, &evs).await.unwrap();
    let s = denied_for_job(&pool, job).await.unwrap().unwrap();
    assert_eq!(
        s.count, 28,
        "1+2+...+7; the other job's rows are not counted"
    );
    let dests: Vec<&str> = s.items.iter().map(|i| i.dest.as_str()).collect();
    assert_eq!(
        dests,
        [
            "d7.example:443",
            "d6.example:443",
            "d5.example:443",
            "d4.example:443",
            "d3.example:443"
        ]
    );
    assert_eq!(
        (s.items[0].reason.as_str(), s.items[0].source.as_str()),
        ("not_admitted", "broker")
    );
}

#[tokio::test]
async fn denied_for_job_fold_only_has_count_and_no_items() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (job, user) = registered(&pool).await;
    let evs: Vec<NewEvent> = (0..52)
        .map(|i| ev(job, user, &format!("d{i}.example:443"), "dial_failed", 1))
        .collect();
    ingest(&pool, &evs).await.unwrap();
    // Drop the non-fold rows: only the fold row (count 2) is left.
    let both = denied_for_job(&pool, job).await.unwrap().unwrap();
    assert!(
        both.fold && both.items.len() == 5 && both.count == 52,
        "items and a fold row: {both:?}"
    );
    sqlx::query("DELETE FROM egress_event WHERE job_id = $1 AND dest <> '*'")
        .bind(job)
        .execute(&pool)
        .await
        .unwrap();
    let s = denied_for_job(&pool, job).await.unwrap().unwrap();
    assert_eq!(s.count, 2);
    assert!(s.fold && s.items.is_empty());
}

#[tokio::test]
async fn denied_for_job_none_for_unknown_job() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    assert_eq!(denied_for_job(&pool, Uuid::new_v4()).await.unwrap(), None);
}
