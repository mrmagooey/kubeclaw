//! `coordinator_instance` rows and the instance-lock SQL (docs/specs/2026-12-11-v2-coordinator-ha.md HA-D3, HA-D4).
use kubeclaw_store::coordinator_instance::{
    applied_schema_version, clear_ready, heartbeat, is_alive, is_alive_now, list, list_alive,
    mark_ready, mark_stopped, prune_old, register, NewInstance, ALIVE_SQL, ALIVE_WINDOW_SECS,
};
use kubeclaw_store::singleton::{
    backend_pid, instance_lock_name, lock_held_by, lock_key_for, lock_takeable, pooler_session_ok,
    try_lock, unlock,
};
use kubeclaw_test_support::{fresh_db, fresh_db_url};
use sqlx::{Connection, PgConnection, PgPool};
use uuid::Uuid;

fn new_instance(id: Uuid) -> NewInstance {
    NewInstance {
        id,
        pod_name: "kubeclaw-coordinator-0".into(),
        pod_ip: "10.0.0.7".into(),
        gateway_port: 8080,
        admin_port: 8081,
        grpc_port: 8082,
        tls: false,
        binary_version: "0.1.0".into(),
        schema_version: 110,
        mode: "active".into(),
    }
}

async fn age(pool: &PgPool, id: Uuid, col: &str, interval: &str) {
    sqlx::query(&format!(
        "UPDATE coordinator_instance SET {col} = now() - interval '{interval}' WHERE id = $1"
    ))
    .bind(id)
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn register_then_heartbeat_keeps_the_row_alive() {
    let (pool, _g) = fresh_db().await;
    let id = Uuid::new_v4();
    register(&pool, &new_instance(id)).await.unwrap();
    assert!(is_alive(&pool, id).await.unwrap());
    let alive = list_alive(&pool).await.unwrap();
    assert_eq!(alive.len(), 1);
    assert_eq!(alive[0].id, id);
    assert!(alive[0].ready_since.is_none());
    assert!(is_alive_now(&alive[0]));
    age(&pool, id, "last_seen_at", "16 seconds").await;
    assert!(!is_alive(&pool, id).await.unwrap());
    assert!(list_alive(&pool).await.unwrap().is_empty());
    let all = list(&pool).await.unwrap();
    assert_eq!(all.len(), 1);
    assert!(!is_alive_now(&all[0]));
    assert!(heartbeat(&pool, id).await.unwrap());
    assert!(is_alive(&pool, id).await.unwrap());
}

#[tokio::test]
async fn a_stopped_row_is_never_alive_and_heartbeat_does_not_revive_it() {
    let (pool, _g) = fresh_db().await;
    let id = Uuid::new_v4();
    register(&pool, &new_instance(id)).await.unwrap();
    mark_ready(&pool, id).await.unwrap();
    mark_stopped(&pool, id).await.unwrap();
    assert!(!heartbeat(&pool, id).await.unwrap());
    assert!(!is_alive(&pool, id).await.unwrap());
    let row = &list(&pool).await.unwrap()[0];
    assert!(row.stopped_at.is_some());
    assert!(row.ready_since.is_none());
    assert!(!is_alive_now(row));
}

#[tokio::test]
async fn mark_ready_and_clear_ready_set_and_clear_ready_since() {
    let (pool, _g) = fresh_db().await;
    let id = Uuid::new_v4();
    register(&pool, &new_instance(id)).await.unwrap();
    mark_ready(&pool, id).await.unwrap();
    let first = list(&pool).await.unwrap()[0].ready_since;
    assert!(first.is_some());
    mark_ready(&pool, id).await.unwrap();
    assert_eq!(list(&pool).await.unwrap()[0].ready_since, first);
    clear_ready(&pool, id).await.unwrap();
    assert!(list(&pool).await.unwrap()[0].ready_since.is_none());
    mark_stopped(&pool, id).await.unwrap();
    mark_ready(&pool, id).await.unwrap();
    assert!(list(&pool).await.unwrap()[0].ready_since.is_none());
}

#[tokio::test]
async fn prune_old_deletes_only_rows_older_than_the_cutoff() {
    let (pool, _g) = fresh_db().await;
    let (stopped, unstopped, fresh) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    for id in [stopped, unstopped, fresh] {
        register(&pool, &new_instance(id)).await.unwrap();
    }
    mark_stopped(&pool, stopped).await.unwrap();
    age(&pool, stopped, "stopped_at", "8 days").await;
    age(&pool, unstopped, "last_seen_at", "8 days").await;
    assert_eq!(prune_old(&pool, 168).await.unwrap(), 2);
    let left = list(&pool).await.unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].id, fresh);
    assert_eq!(prune_old(&pool, 168).await.unwrap(), 0);
}

#[tokio::test]
async fn applied_schema_version_is_the_highest_migration_number() {
    let (pool, _g) = fresh_db().await;
    let v = applied_schema_version(&pool).await.unwrap();
    assert!(v >= 110, "{v}");
    let max: i64 = sqlx::query_scalar("SELECT max(version) FROM _sqlx_migrations WHERE success")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(i64::from(v), max);
}

#[tokio::test]
async fn register_twice_with_one_id_fails() {
    let (pool, _g) = fresh_db().await;
    let id = Uuid::new_v4();
    register(&pool, &new_instance(id)).await.unwrap();
    assert!(register(&pool, &new_instance(id)).await.is_err());
}

#[tokio::test]
async fn the_alive_predicate_constant_matches_the_window() {
    assert!(ALIVE_SQL.contains(&format!("interval '{ALIVE_WINDOW_SECS} seconds'")));
    assert!(ALIVE_SQL.contains("stopped_at IS NULL"));
}

#[tokio::test]
async fn lock_takeable_is_false_while_a_session_holds_the_key_and_true_after_it_closes() {
    let (url, _g) = fresh_db_url().await;
    let mut a = PgConnection::connect(&url).await.unwrap();
    let mut b = PgConnection::connect(&url).await.unwrap();
    let key = lock_key_for(&mut a, &instance_lock_name(Uuid::new_v4()))
        .await
        .unwrap();
    assert!(try_lock(&mut a, key).await.unwrap());
    assert!(!lock_takeable(&mut b, key).await.unwrap());
    a.close().await.unwrap();
    // The backend releases A's session lock asynchronously: poll up to ~2 s.
    let mut takeable = false;
    for _ in 0..20 {
        if lock_takeable(&mut b, key).await.unwrap() {
            takeable = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(
        takeable,
        "the lock was still held 2 s after the holder closed"
    );
    // B did not keep the lock: a third connection can take it.
    let mut c = PgConnection::connect(&url).await.unwrap();
    assert!(try_lock(&mut c, key).await.unwrap());
    unlock(&mut c, key).await.unwrap();
}

#[tokio::test]
async fn the_instance_lock_name_is_the_spec_text() {
    let id = Uuid::new_v4();
    assert_eq!(
        instance_lock_name(id),
        format!("kubeclaw-coordinator-instance:{id}")
    );
}

#[tokio::test]
async fn pooler_session_ok_is_true_on_a_session_connection() {
    let (url, _g) = fresh_db_url().await;
    let mut a = PgConnection::connect(&url).await.unwrap();
    let key = lock_key_for(&mut a, "kubeclaw-coordinator-pooler-probe")
        .await
        .unwrap();
    assert!(pooler_session_ok(&mut a, key).await.unwrap());
    // The probe released its lock.
    let mut b = PgConnection::connect(&url).await.unwrap();
    assert!(try_lock(&mut b, key).await.unwrap());
}

#[tokio::test]
async fn the_pooler_check_primitives_detect_statements_split_across_backends() {
    let (url, _g) = fresh_db_url().await;
    let mut a = PgConnection::connect(&url).await.unwrap();
    let mut b = PgConnection::connect(&url).await.unwrap();
    let key = lock_key_for(&mut a, "kubeclaw-coordinator-pooler-probe")
        .await
        .unwrap();
    let pid = backend_pid(&mut a).await.unwrap();
    assert!(try_lock(&mut b, key).await.unwrap());
    assert!(!lock_held_by(&mut b, pid, key).await.unwrap());
    let bpid = backend_pid(&mut b).await.unwrap();
    assert!(lock_held_by(&mut b, bpid, key).await.unwrap());
}
