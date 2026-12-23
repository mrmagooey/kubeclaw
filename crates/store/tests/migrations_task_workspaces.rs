//! Migration 0123 (docs/specs/2026-12-23-v2-task-workspaces.md TW5, TW6, TW8, TW13, TW17): `task_id` in the warm sandbox and managed
//! volume keys, `holder_warm_id`, `retain_seconds` and the task volume class shape. Old rows are seeded at version 122.

use kubeclaw_store::warm_sandbox::{self as warm, Caps, NewWarm};
use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;
use std::time::Duration;
use uuid::Uuid;

async fn migrate_to(pool: &PgPool, version: i64) {
    let mut m = sqlx::migrate!("./migrations");
    m.migrations = m
        .migrations
        .iter()
        .filter(|x| x.version <= version)
        .cloned()
        .collect::<Vec<_>>()
        .into();
    m.run(pool).await.expect("partial migrate");
}

async fn db_at(version: i64) -> (PgPool, kubeclaw_test_support::Guard) {
    let (pool, g) =
        kubeclaw_test_support::empty_db_with(PgPoolOptions::new().max_connections(5)).await;
    migrate_to(&pool, version).await;
    (pool, g)
}

/// SQLSTATE and constraint (or index) name of a failed statement.
fn failure(r: Result<sqlx::postgres::PgQueryResult, sqlx::Error>) -> (String, String) {
    match r {
        Err(sqlx::Error::Database(e)) => (
            e.code().map(|c| c.to_string()).unwrap_or_default(),
            e.constraint().unwrap_or_default().to_string(),
        ),
        other => panic!("expected a database error, got {other:?}"),
    }
}

async fn count_named(pool: &PgPool, catalog: &str, col: &str, name: &str) -> i64 {
    sqlx::query_scalar(&format!("SELECT count(*) FROM {catalog} WHERE {col} = $1"))
        .bind(name)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn old_constraint_and_index_names_exist_at_0122() {
    let (pool, _g) = db_at(122).await;
    for c in [
        "volume_class_scope_check",
        "volume_class_scope_shape",
        "managed_volume_scope_check",
        "managed_volume_scope_key",
        "warm_sandbox_scope_pkey",
    ] {
        assert_eq!(
            count_named(&pool, "pg_constraint", "conname", c).await,
            1,
            "{c}"
        );
    }
    for i in ["warm_sandbox_live_idx", "managed_volume_live_idx"] {
        assert_eq!(
            count_named(&pool, "pg_indexes", "indexname", i).await,
            1,
            "{i}"
        );
    }
}

async fn insert_warm(
    pool: &PgPool,
    sandbox: &str,
    conv: Uuid,
    task: Option<Uuid>,
    state: &str,
) -> Result<sqlx::postgres::PgQueryResult, sqlx::Error> {
    let id = Uuid::new_v4();
    sqlx::query(&format!(
        "INSERT INTO warm_sandbox (id, sandbox, principal, conversation_id, {}pod_name, fingerprint, state, expires_at, generation) \
         VALUES ($1, $2, $3, $4, {}'p-' || $1::text, 'f', $6, now() + interval '1 hour', 1)",
        if task.is_some() { "task_id, " } else { "" },
        if task.is_some() { "$5, " } else { "" },
    ))
    .bind(id)
    .bind(sandbox)
    .bind(Uuid::nil())
    .bind(conv)
    .bind(task)
    .bind(state)
    .execute(pool)
    .await
}

#[tokio::test]
async fn existing_rows_survive_0123() {
    let (pool, _g) = db_at(122).await;
    let conv = Uuid::new_v4();
    insert_warm(&pool, "box", conv, None, "ready")
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO warm_sandbox_scope (sandbox, principal, conversation_id, generation) VALUES ('box', $1, $2, 3)",
    )
    .bind(Uuid::nil())
    .bind(conv)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO warm_sandbox_scope (sandbox, principal, conversation_id, generation) VALUES ('other', $1, $2, 1)",
    )
    .bind(Uuid::nil())
    .bind(conv)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO volume_class (name, scope, claim) VALUES ('dep', 'deployment', 'operator-claim')",
    )
    .execute(&pool)
    .await
    .unwrap();
    for (name, scope) in [("pc", "principal"), ("cc", "conversation")] {
        sqlx::query(
            "INSERT INTO volume_class (name, scope, size_mib, idle_days) VALUES ($1, $2, 64, 30)",
        )
        .bind(name)
        .bind(scope)
        .execute(&pool)
        .await
        .unwrap();
    }
    sqlx::query(
        "INSERT INTO managed_volume (id, class, scope, principal, conversation_id, pvc_name, size_mib, state) \
         VALUES (gen_random_uuid(), 'cc', 'conversation', $1, $2, 'pvc-1', 64, 'ready')",
    )
    .bind(Uuid::nil())
    .bind(conv)
    .execute(&pool)
    .await
    .unwrap();
    // A principal-scope volume, and a busy volume under a per-call lease.
    sqlx::query(
        "INSERT INTO managed_volume (id, class, scope, principal, pvc_name, size_mib, state) \
         VALUES (gen_random_uuid(), 'pc', 'principal', $1, 'pvc-2', 64, 'ready')",
    )
    .bind(Uuid::nil())
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO managed_volume (id, class, scope, principal, conversation_id, pvc_name, size_mib, state, owner_instance, lease_until) \
         VALUES (gen_random_uuid(), 'cc', 'conversation', $1, $2, 'pvc-3', 64, 'busy', gen_random_uuid(), now() + interval '1 minute')",
    )
    .bind(Uuid::nil())
    .bind(Uuid::new_v4())
    .execute(&pool)
    .await
    .unwrap();

    migrate_to(&pool, 123).await;

    let (t, n): (Option<Uuid>, i64) =
        sqlx::query_as("SELECT task_id, count(*) OVER () FROM warm_sandbox")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!((t, n), (None, 1));
    let scopes: Vec<(Uuid, Option<Uuid>, i32)> = sqlx::query_as(
        "SELECT id, task_id, generation FROM warm_sandbox_scope ORDER BY generation DESC",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(scopes.len(), 2);
    assert!(scopes.iter().all(|(id, t, _)| !id.is_nil() && t.is_none()));
    assert_eq!(scopes.iter().map(|s| s.2).collect::<Vec<_>>(), vec![3, 1]);
    #[derive(Debug, PartialEq, sqlx::FromRow)]
    struct Survivor {
        class: String,
        state: String,
        task_id: Option<Uuid>,
        holder_warm_id: Option<Uuid>,
        owned: bool,
        leased: bool,
    }
    let survivor = |class: &str, state: &str, held: bool| Survivor {
        class: class.into(),
        state: state.into(),
        task_id: None,
        holder_warm_id: None,
        owned: held,
        leased: held,
    };
    let vols: Vec<Survivor> = sqlx::query_as(
        "SELECT class, state, task_id, holder_warm_id, owner_instance IS NOT NULL AS owned, lease_until IS NOT NULL AS leased \
         FROM managed_volume ORDER BY pvc_name",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        vols,
        vec![
            survivor("cc", "ready", false),
            survivor("pc", "ready", false),
            survivor("cc", "busy", true),
        ]
    );
    let dep: (String, Option<String>, Option<i32>, i32) = sqlx::query_as(
        "SELECT scope, claim, size_mib, retain_seconds FROM volume_class WHERE name = 'dep'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        dep,
        ("deployment".into(), Some("operator-claim".into()), None, 0)
    );
    let r: Vec<i32> = sqlx::query_scalar("SELECT retain_seconds FROM volume_class")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(r, vec![0, 0, 0]);
}

/// A volume row's variable columns: scope, conversation, task, state, and whether it has an owner, a lease and a holder.
struct Vol {
    scope: &'static str,
    conv: Option<Uuid>,
    task: Option<Uuid>,
    state: &'static str,
    owner: bool,
    lease: bool,
    holder: bool,
}

impl Vol {
    fn new(
        scope: &'static str,
        conv: Option<Uuid>,
        task: Option<Uuid>,
        state: &'static str,
    ) -> Self {
        Vol {
            scope,
            conv,
            task,
            state,
            owner: false,
            lease: false,
            holder: false,
        }
    }
}

async fn insert_volume(
    pool: &PgPool,
    v: Vol,
) -> Result<sqlx::postgres::PgQueryResult, sqlx::Error> {
    sqlx::query(
        "INSERT INTO managed_volume (id, class, scope, principal, conversation_id, task_id, pvc_name, size_mib, state, \
            owner_instance, lease_until, holder_warm_id) \
         VALUES ($1, 'tc', $2, $3, $4, $5, 'pvc-' || $1::text, 64, $6, \
            CASE WHEN $7 THEN gen_random_uuid() END, CASE WHEN $8 THEN now() + interval '1 minute' END, \
            CASE WHEN $9 THEN gen_random_uuid() END)",
    )
    .bind(Uuid::new_v4())
    .bind(v.scope)
    .bind(Uuid::nil())
    .bind(v.conv)
    .bind(v.task)
    .bind(v.state)
    .bind(v.owner)
    .bind(v.lease)
    .bind(v.holder)
    .execute(pool)
    .await
}

async fn put_class(pool: &PgPool, name: &str) {
    sqlx::query(
        "INSERT INTO volume_class (name, scope, size_mib, retain_seconds) VALUES ($1, 'task', 64, 0)",
    )
    .bind(name)
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn task_rows_need_a_conversation_and_a_task_id() {
    let (pool, _g) = db_at(123).await;
    put_class(&pool, "tc").await;
    let (c, t) = (Some(Uuid::new_v4()), Some(Uuid::new_v4()));
    for (scope, conv, task) in [
        ("task", None, t),
        ("task", c, None),
        ("conversation", c, t),
        ("principal", None, t),
    ] {
        let r = insert_volume(&pool, Vol::new(scope, conv, task, "ready")).await;
        assert_eq!(
            failure(r),
            ("23514".into(), "managed_volume_scope_key".into()),
            "{scope} {conv:?} {task:?}"
        );
    }
    insert_volume(&pool, Vol::new("task", c, t, "ready"))
        .await
        .unwrap();
}

#[tokio::test]
async fn a_holder_needs_busy_or_erasing_and_no_owner_or_lease() {
    let (pool, _g) = db_at(123).await;
    put_class(&pool, "tc").await;
    let shape = (
        "23514".to_string(),
        "managed_volume_holder_shape".to_string(),
    );
    // (state, owner, lease)
    for (state, owner, lease) in [
        ("ready", false, false),
        ("busy", true, false),
        ("busy", false, true),
    ] {
        let r = insert_volume(
            &pool,
            Vol {
                owner,
                lease,
                holder: true,
                ..Vol::new("task", Some(Uuid::new_v4()), Some(Uuid::new_v4()), state)
            },
        )
        .await;
        assert_eq!(failure(r), shape, "{state} {owner} {lease}");
    }
    for state in ["busy", "erasing"] {
        insert_volume(
            &pool,
            Vol {
                holder: true,
                ..Vol::new("task", Some(Uuid::new_v4()), Some(Uuid::new_v4()), state)
            },
        )
        .await
        .unwrap();
    }
}

async fn class(
    pool: &PgPool,
    name: &str,
    scope: &str,
    cols: &str,
    vals: &str,
) -> Result<sqlx::postgres::PgQueryResult, sqlx::Error> {
    sqlx::query(&format!(
        "INSERT INTO volume_class (name, scope, {cols}) VALUES ('{name}', '{scope}', {vals})"
    ))
    .execute(pool)
    .await
}

#[tokio::test]
async fn retain_seconds_and_the_task_class_shape() {
    let (pool, _g) = db_at(123).await;
    for (n, v) in [("r1", "86401"), ("r2", "-1")] {
        let r = class(
            &pool,
            n,
            "task",
            "size_mib, retain_seconds",
            &format!("64, {v}"),
        )
        .await;
        assert_eq!(failure(r).0, "23514", "retain {v}");
    }
    let r = class(
        &pool,
        "p1",
        "principal",
        "size_mib, idle_days, retain_seconds",
        "64, 30, 3600",
    )
    .await;
    assert_eq!(
        failure(r),
        ("23514".into(), "volume_class_retain_shape".into())
    );
    let shape = ("23514".to_string(), "volume_class_scope_shape".to_string());
    for (n, cols, vals) in [
        ("t1", "size_mib, idle_days", "64, 30"),
        ("t2", "size_mib, claim", "64, 'pvc'"),
        ("t3", "retain_seconds", "10"),
    ] {
        assert_eq!(
            failure(class(&pool, n, "task", cols, vals).await),
            shape,
            "{n}"
        );
    }
    class(&pool, "ok1", "task", "size_mib, retain_seconds", "64, 3600")
        .await
        .unwrap();
    class(
        &pool,
        "ok2",
        "task",
        "size_mib, storage_class",
        "64, 'fast'",
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn null_task_keys_stay_unique_and_distinct_tasks_do_not_collide() {
    let (pool, _g) = db_at(123).await;
    let conv = Uuid::new_v4();
    let (t1, t2) = (Uuid::new_v4(), Uuid::new_v4());

    // warm_sandbox_live_idx
    let dup = ("23505".to_string(), "warm_sandbox_live_idx".to_string());
    insert_warm(&pool, "box", conv, None, "ready")
        .await
        .unwrap();
    assert_eq!(
        failure(insert_warm(&pool, "box", conv, None, "ready").await),
        dup
    );
    insert_warm(&pool, "box", conv, Some(t1), "ready")
        .await
        .unwrap();
    insert_warm(&pool, "box", conv, Some(t2), "ready")
        .await
        .unwrap();
    assert_eq!(
        failure(insert_warm(&pool, "box", conv, Some(t1), "busy").await),
        dup
    );
    insert_warm(&pool, "box", conv, Some(t1), "stopping")
        .await
        .unwrap();
    insert_warm(&pool, "box", conv, None, "stopping")
        .await
        .unwrap();

    // warm_sandbox_scope_key_idx
    let scope = |task: Option<Uuid>| {
        sqlx::query(
            "INSERT INTO warm_sandbox_scope (sandbox, principal, conversation_id, task_id, generation) VALUES ('box', $1, $2, $3, 1)",
        )
        .bind(Uuid::nil())
        .bind(conv)
        .bind(task)
        .execute(&pool)
    };
    scope(None).await.unwrap();
    let dup = (
        "23505".to_string(),
        "warm_sandbox_scope_key_idx".to_string(),
    );
    assert_eq!(failure(scope(None).await), dup);
    scope(Some(t1)).await.unwrap();
    scope(Some(t2)).await.unwrap();
    assert_eq!(failure(scope(Some(t1)).await), dup);

    // managed_volume_live_idx
    put_class(&pool, "tc").await;
    sqlx::query("INSERT INTO volume_class (name, scope, size_mib, idle_days) VALUES ('cc', 'conversation', 64, 1)")
        .execute(&pool)
        .await
        .unwrap();
    let vol = |class: &'static str,
               scope: &'static str,
               task: Option<Uuid>,
               state: &'static str| {
        sqlx::query(
            "INSERT INTO managed_volume (id, class, scope, principal, conversation_id, task_id, pvc_name, size_mib, state) \
             VALUES ($1, $2, $3, $4, $5, $6, 'pvc-' || $1::text, 64, $7)",
        )
        .bind(Uuid::new_v4())
        .bind(class)
        .bind(scope)
        .bind(Uuid::nil())
        .bind(conv)
        .bind(task)
        .bind(state)
        .execute(&pool)
    };
    let dup = ("23505".to_string(), "managed_volume_live_idx".to_string());
    vol("cc", "conversation", None, "ready").await.unwrap();
    assert_eq!(failure(vol("cc", "conversation", None, "busy").await), dup);
    vol("cc", "conversation", None, "erasing").await.unwrap();
    vol("tc", "task", Some(t1), "ready").await.unwrap();
    vol("tc", "task", Some(t2), "ready").await.unwrap();
    assert_eq!(failure(vol("tc", "task", Some(t1), "ready").await), dup);
    vol("tc", "task", Some(t1), "erasing").await.unwrap();
}

#[tokio::test]
async fn start_row_upserts_the_scope_with_a_null_task() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "c1", "none").await;
    let user = insert_user(&pool, "alice", None, "active").await;
    let conv = Uuid::new_v4();
    sqlx::query("INSERT INTO conversation (id, channel_instance_id, conversation_ref) VALUES ($1, 'c1', $1::text)")
        .bind(conv)
        .execute(&pool)
        .await
        .unwrap();
    let caps = Caps {
        per_principal: 10,
        task_per_principal: 10,
        total: 50,
    };
    let start = || async {
        let id = Uuid::new_v4();
        let pod = format!("pod-{id}");
        warm::start_row(
            &pool,
            &NewWarm {
                id,
                sandbox: "box",
                principal: user,
                conversation_id: conv,
                task_id: None,
                pod_name: &pod,
                fingerprint: "f",
                lifetime: Duration::from_secs(3600),
            },
            caps,
            Uuid::new_v4(),
            Duration::from_secs(60),
        )
        .await
        .unwrap()
    };
    let first = start().await;
    assert_eq!(first.generation, 1);
    sqlx::query("UPDATE warm_sandbox SET state = 'stopping' WHERE id = $1")
        .bind(first.id)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(start().await.generation, 2);
}
