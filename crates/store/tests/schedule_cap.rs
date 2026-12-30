//! The per-principal active-schedule cap: decided inside the creating transaction, after the instance lock and then
//! the principal lock.
use chrono::{Duration, Utc};
use kubeclaw_store::schedule::{
    advance_next_fire_at, cancel_owned_schedule, create_schedule, create_schedule_capped,
    due_schedules, list_conversation_schedules, mark_schedule_failed, CancelOutcome, CreateOutcome,
    ScheduleId, Trigger, MAX_ACTIVE_SCHEDULES,
};
use kubeclaw_store::{PrincipalId, ANONYMOUS_PRINCIPAL};
use kubeclaw_test_support::fixtures::insert_user;
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;
use std::time::Duration as StdDuration;

async fn test_pool() -> (PgPool, kubeclaw_test_support::Guard) {
    kubeclaw_test_support::fresh_db_with(PgPoolOptions::new().max_connections(16)).await
}

async fn seed_instance(pool: &PgPool, id: &str) {
    sqlx::query(
        r#"INSERT INTO channel_manifest (type, image, credential_mode, verification)
           VALUES ('test-channel',
                   'ghcr.io/kubeclaw/test@sha256:dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd',
                   'brokered', 'none')
           ON CONFLICT DO NOTHING"#,
    )
    .execute(pool)
    .await
    .expect("seed channel_manifest");
    sqlx::query(
        "INSERT INTO channel_instance (id, type, config) VALUES ($1, 'test-channel', '{}'::jsonb) ON CONFLICT DO NOTHING",
    )
    .bind(id)
    .execute(pool)
    .await
    .expect("seed channel_instance");
}

fn later() -> Trigger {
    Trigger::OneShot(Utc::now() + Duration::days(30))
}

fn cron() -> Trigger {
    Trigger::Cron("0 0 * * * *".to_string())
}

async fn capped(pool: &PgPool, p: PrincipalId, inst: &str, trigger: Trigger) -> CreateOutcome {
    create_schedule_capped(pool, p, inst, "C-1", "payload", trigger)
        .await
        .expect("capped create")
}

async fn created(pool: &PgPool, p: PrincipalId, inst: &str, trigger: Trigger) -> ScheduleId {
    match capped(pool, p, inst, trigger).await {
        CreateOutcome::Created { id, .. } => id,
        CreateOutcome::CapReached => panic!("unexpected CapReached"),
    }
}

async fn row_count(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM schedule")
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn user(pool: &PgPool, name: &str) -> PrincipalId {
    PrincipalId(insert_user(pool, name, None, "active").await)
}

#[tokio::test]
async fn the_33rd_active_schedule_is_refused_and_the_32nd_is_created() {
    let (pool, _g) = test_pool().await;
    seed_instance(&pool, "chan-1").await;
    let p = user(&pool, "u1").await;
    let mut first = None;
    for n in 1..=MAX_ACTIVE_SCHEDULES {
        match capped(&pool, p, "chan-1", cron()).await {
            CreateOutcome::Created { id, active } => {
                assert_eq!(active, n);
                first.get_or_insert(id);
            }
            CreateOutcome::CapReached => panic!("schedule {n} refused"),
        }
    }
    assert_eq!(
        capped(&pool, p, "chan-1", cron()).await,
        CreateOutcome::CapReached
    );
    assert_eq!(row_count(&pool).await, 32, "the refused call writes no row");
    // Control: one cancelled frees exactly one slot.
    let out = cancel_owned_schedule(&pool, p, "chan-1", "C-1", first.unwrap())
        .await
        .unwrap();
    assert_eq!(out, CancelOutcome::Cancelled);
    assert!(matches!(
        capped(&pool, p, "chan-1", cron()).await,
        CreateOutcome::Created { active: 32, .. }
    ));
    assert_eq!(
        capped(&pool, p, "chan-1", cron()).await,
        CreateOutcome::CapReached
    );
}

#[tokio::test]
async fn cancelled_failed_and_retired_one_shots_do_not_count() {
    let (pool, _g) = test_pool().await;
    seed_instance(&pool, "chan-1").await;
    let p = user(&pool, "u1").await;
    let mut ids = Vec::new();
    for _ in 0..MAX_ACTIVE_SCHEDULES {
        ids.push(created(&pool, p, "chan-1", later()).await);
    }
    assert_eq!(
        capped(&pool, p, "chan-1", cron()).await,
        CreateOutcome::CapReached
    );

    // Control: an unfired one-shot counted (above); cancelling frees a slot.
    cancel_owned_schedule(&pool, p, "chan-1", "C-1", ids[0])
        .await
        .unwrap();
    assert!(matches!(
        capped(&pool, p, "chan-1", cron()).await,
        CreateOutcome::Created { .. }
    ));
    assert_eq!(
        capped(&pool, p, "chan-1", cron()).await,
        CreateOutcome::CapReached
    );

    // Failed alone frees a slot.
    let _ = mark_schedule_failed(&pool, ids[1], "grant revoked")
        .await
        .unwrap();
    assert!(matches!(
        capped(&pool, p, "chan-1", cron()).await,
        CreateOutcome::Created { .. }
    ));
    assert_eq!(
        capped(&pool, p, "chan-1", cron()).await,
        CreateOutcome::CapReached
    );

    // A retired one-shot alone frees a slot.
    let _ = advance_next_fire_at(&pool, ids[2], &later(), Utc::now())
        .await
        .unwrap();
    let infinite: bool = sqlx::query_scalar(
        "SELECT next_fire_at = 'infinity'::timestamptz FROM schedule WHERE id = $1",
    )
    .bind(ids[2].0)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(infinite, "the one-shot was retired");
    assert!(matches!(
        capped(&pool, p, "chan-1", cron()).await,
        CreateOutcome::Created { .. }
    ));
    assert_eq!(
        capped(&pool, p, "chan-1", cron()).await,
        CreateOutcome::CapReached
    );
}

#[tokio::test]
async fn the_count_is_across_instances_for_a_named_principal() {
    let (pool, _g) = test_pool().await;
    seed_instance(&pool, "chan-a").await;
    seed_instance(&pool, "chan-b").await;
    let p = user(&pool, "u1").await;
    let other = user(&pool, "u2").await;
    for _ in 0..16 {
        created(&pool, p, "chan-a", cron()).await;
        created(&pool, p, "chan-b", cron()).await;
    }
    assert_eq!(
        capped(&pool, p, "chan-a", cron()).await,
        CreateOutcome::CapReached
    );
    assert_eq!(
        capped(&pool, p, "chan-b", cron()).await,
        CreateOutcome::CapReached
    );
    // Another principal is unaffected.
    assert!(matches!(
        capped(&pool, other, "chan-a", cron()).await,
        CreateOutcome::Created { active: 1, .. }
    ));
}

#[tokio::test]
async fn the_anonymous_principal_is_counted_per_instance() {
    let (pool, _g) = test_pool().await;
    seed_instance(&pool, "chan-a").await;
    seed_instance(&pool, "chan-b").await;
    let anon = PrincipalId(ANONYMOUS_PRINCIPAL);
    let named = user(&pool, "u1").await;
    for _ in 0..32 {
        created(&pool, anon, "chan-a", cron()).await;
    }
    assert_eq!(
        capped(&pool, anon, "chan-a", cron()).await,
        CreateOutcome::CapReached
    );
    assert!(matches!(
        capped(&pool, anon, "chan-b", cron()).await,
        CreateOutcome::Created { active: 1, .. }
    ));
    // A named principal's count on A does not see the anonymous rows.
    assert!(matches!(
        capped(&pool, named, "chan-a", cron()).await,
        CreateOutcome::Created { active: 1, .. }
    ));
}

#[tokio::test]
async fn schedules_above_the_cap_still_fire_cancel_and_list() {
    let (pool, _g) = test_pool().await;
    seed_instance(&pool, "chan-1").await;
    let p = user(&pool, "u1").await;
    let mut ids = Vec::new();
    for _ in 0..35 {
        let id = create_schedule(
            &pool,
            p,
            "chan-1",
            "C-1",
            "p",
            Trigger::OneShot(Utc::now() - Duration::seconds(5)),
        )
        .await
        .unwrap();
        ids.push(id);
    }
    let due = due_schedules(&pool, Utc::now()).await.unwrap();
    assert_eq!(due.len(), 35);
    assert_eq!(
        list_conversation_schedules(&pool, p, "chan-1", "C-1", 100)
            .await
            .unwrap()
            .len(),
        35
    );
    assert_eq!(
        capped(&pool, p, "chan-1", cron()).await,
        CreateOutcome::CapReached
    );
    // Cancel down to 33, 32: still refused at 32, created at 31.
    for id in &ids[..3] {
        assert_eq!(
            cancel_owned_schedule(&pool, p, "chan-1", "C-1", *id)
                .await
                .unwrap(),
            CancelOutcome::Cancelled
        );
    }
    assert_eq!(
        capped(&pool, p, "chan-1", cron()).await,
        CreateOutcome::CapReached,
        "32 remain"
    );
    cancel_owned_schedule(&pool, p, "chan-1", "C-1", ids[3])
        .await
        .unwrap();
    assert!(matches!(
        capped(&pool, p, "chan-1", cron()).await,
        CreateOutcome::Created { active: 32, .. }
    ));
}

async fn race(pool: &PgPool, jobs: Vec<(PrincipalId, &'static str)>) -> (usize, usize) {
    let mut set = tokio::task::JoinSet::new();
    for (p, inst) in jobs {
        let pool = pool.clone();
        set.spawn(async move {
            create_schedule_capped(&pool, p, inst, "C-1", "x", cron())
                .await
                .unwrap()
        });
    }
    let (mut ok, mut refused) = (0, 0);
    while let Some(r) = set.join_next().await {
        match r.unwrap() {
            CreateOutcome::Created { .. } => ok += 1,
            CreateOutcome::CapReached => refused += 1,
        }
    }
    (ok, refused)
}

#[tokio::test]
async fn concurrent_creators_cannot_exceed_the_cap() {
    let (pool, _g) = test_pool().await;
    seed_instance(&pool, "chan-a").await;
    seed_instance(&pool, "chan-b").await;
    let p = user(&pool, "u1").await;
    for _ in 0..30 {
        created(&pool, p, "chan-a", cron()).await;
    }
    // Two instances, one principal: the principal lock serialises them.
    let jobs = (0..8)
        .map(|i| (p, if i % 2 == 0 { "chan-a" } else { "chan-b" }))
        .collect();
    assert_eq!(race(&pool, jobs).await, (2, 6));
    let active: i64 = sqlx::query_scalar("SELECT count(*) FROM schedule WHERE principal = $1")
        .bind(p.0)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(active, 32);

    // One instance.
    let q = user(&pool, "u2").await;
    for _ in 0..30 {
        created(&pool, q, "chan-a", cron()).await;
    }
    assert_eq!(race(&pool, vec![(q, "chan-a"); 8]).await, (2, 6));

    // Control: a different principal per task does not block or refuse.
    let mut jobs = Vec::new();
    for i in 0..8 {
        jobs.push((user(&pool, &format!("solo-{i}")).await, "chan-a"));
    }
    assert_eq!(race(&pool, jobs).await, (8, 0));
}

/// Rebuilds the advisory-lock key from `pg_locks` (classid and objid halves); the shift wraps for a negative int8 hash, which matches the stored halves.
fn key_state_sql(which: &str) -> String {
    format!(
        "SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' AND granted = {which} \
         AND database = (SELECT oid FROM pg_database WHERE datname = current_database()) \
         AND ((classid::bigint << 32) | objid::bigint) = hashtextextended($1, 0)"
    )
}

#[tokio::test]
async fn create_takes_the_instance_lock_before_the_principal_lock() {
    let (pool, _g) = test_pool().await;
    seed_instance(&pool, "chan-1").await;
    let p = user(&pool, "u1").await;
    let principal_key = format!("schedule_principal:{}", p.0);
    let instance_key = "channel_instance:chan-1";

    let mut holder = pool.acquire().await.unwrap();
    sqlx::query("SELECT pg_advisory_lock(hashtextextended($1, 0))")
        .bind(&principal_key)
        .execute(&mut *holder)
        .await
        .unwrap();

    let creator = {
        let pool = pool.clone();
        tokio::spawn(async move {
            create_schedule_capped(&pool, p, "chan-1", "C-1", "x", cron())
                .await
                .unwrap()
        })
    };
    let mut seen = false;
    for _ in 0..200 {
        let instance_held: i64 = sqlx::query_scalar(&key_state_sql("true"))
            .bind(instance_key)
            .fetch_one(&pool)
            .await
            .unwrap();
        let principal_waiting: i64 = sqlx::query_scalar(&key_state_sql("false"))
            .bind(&principal_key)
            .fetch_one(&pool)
            .await
            .unwrap();
        if instance_held == 1 && principal_waiting == 1 {
            seen = true;
            break;
        }
        tokio::time::sleep(StdDuration::from_millis(50)).await;
    }
    assert!(
        seen,
        "the creator must hold the instance lock while it waits for the principal lock"
    );
    assert!(!creator.is_finished());
    sqlx::query("SELECT pg_advisory_unlock(hashtextextended($1, 0))")
        .bind(&principal_key)
        .execute(&mut *holder)
        .await
        .unwrap();
    drop(holder);
    let out = tokio::time::timeout(StdDuration::from_secs(10), creator)
        .await
        .expect("creator finishes")
        .unwrap();
    assert!(matches!(out, CreateOutcome::Created { .. }));

    // Control: the anonymous principal takes the instance lock alone and never waits on a principal key.
    let anon = PrincipalId(ANONYMOUS_PRINCIPAL);
    let anon_key = format!("schedule_principal:{}", anon.0);
    let mut holder = pool.acquire().await.unwrap();
    sqlx::query("SELECT pg_advisory_lock(hashtextextended($1, 0))")
        .bind(&anon_key)
        .execute(&mut *holder)
        .await
        .unwrap();
    let out = tokio::time::timeout(
        StdDuration::from_secs(10),
        create_schedule_capped(&pool, anon, "chan-1", "C-1", "x", cron()),
    )
    .await
    .expect("the anonymous creator does not wait on the principal key")
    .unwrap();
    assert!(matches!(out, CreateOutcome::Created { .. }));
}

fn is_deadlock(text: &str) -> bool {
    text.contains("40P01") || text.contains("deadlock detected")
}

// A smoke test, not the lock-order guard: nothing but the capped creator takes the `schedule_principal:` lock,
// and the erase paths retry 40P01 internally, so a deadlock here would be absorbed or surface only by chance.
// The real guard is `create_takes_the_instance_lock_before_the_principal_lock`.
#[tokio::test]
async fn creators_an_instance_delete_a_conversation_erase_and_a_principal_erase_do_not_deadlock() {
    let (pool, _g) = test_pool().await;
    let p = user(&pool, "u1").await;
    let victim = user(&pool, "victim").await;
    let admin = user(&pool, "admin").await;
    let run = async {
        for pass in 0..20 {
            seed_instance(&pool, "chan-d").await;
            kubeclaw_store::conversation::load_or_create_conversation(&pool, "chan-d", "C-1")
                .await
                .ok();
            let mut set = tokio::task::JoinSet::new();
            for who in [p, victim, p, victim] {
                let pool = pool.clone();
                set.spawn(async move {
                    create_schedule_capped(&pool, who, "chan-d", "C-1", "x", cron())
                        .await
                        .map(|_| ())
                        .map_err(|e| format!("{e:?}"))
                });
            }
            {
                let pool = pool.clone();
                set.spawn(async move {
                    kubeclaw_store::registry::delete_channel_instance(&pool, "chan-d")
                        .await
                        .map(|_| ())
                        .map_err(|e| format!("{e:?}"))
                });
            }
            {
                let pool = pool.clone();
                set.spawn(async move {
                    kubeclaw_store::conversation::erase(&pool, "chan-d", "C-1")
                        .await
                        .map(|_| ())
                        .map_err(|e| format!("{e:?}"))
                });
            }
            {
                let pool = pool.clone();
                set.spawn(async move {
                    kubeclaw_store::principal_erase::erase_principal_rows(
                        &pool, victim.0, admin, "admin",
                    )
                    .await
                    .map(|_| ())
                    .map_err(|e| format!("{e:?}"))
                });
            }
            while let Some(r) = set.join_next().await {
                if let Err(text) = r.unwrap() {
                    assert!(!is_deadlock(&text), "pass {pass}: deadlock: {text}");
                }
            }
        }
    };
    tokio::time::timeout(StdDuration::from_secs(60), run)
        .await
        .expect("no hang within 60 s");
}
