//! `kubeclaw_store::channel_session` (migration 0117, HA-D15): presence rows, the current session, the firing rule and the dead prune.

use chrono::{Duration as Dur, Utc};
use kubeclaw_store::channel_session::{
    any_alive, current, current_here, delete_own_except, exists, may_fire, newer_alive_elsewhere,
    prune_dead, register, unregister, NewSession,
};
use kubeclaw_store::coordinator_instance::{prune_old, register as register_replica, NewInstance};
use kubeclaw_test_support::fixtures::insert_channel;
use serde_json::json;
use sqlx::postgres::PgListener;
use sqlx::PgPool;
use std::time::Duration;
use uuid::Uuid;

async fn world() -> (PgPool, kubeclaw_test_support::Guard) {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "c1", "none").await;
    insert_channel(&pool, "c2", "none").await;
    (pool, g)
}

async fn replica(pool: &PgPool) -> Uuid {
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
    id
}

async fn attach(pool: &PgPool, channel: &str, instance: Uuid) -> (Uuid, i64) {
    let session_id = Uuid::new_v4();
    let seq = register(
        pool,
        &NewSession {
            session_id,
            channel_instance_id: channel,
            instance,
            features: json!({"acks": true}),
            credential_hash: "h",
        },
    )
    .await
    .unwrap();
    (session_id, seq)
}

async fn set_replica(pool: &PgPool, id: Uuid, col: &str, interval: &str) {
    sqlx::query(&format!(
        "UPDATE coordinator_instance SET {col} = now() - interval '{interval}' WHERE id = $1"
    ))
    .bind(id)
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn attach_seq_increases_across_registrations_and_register_notifies_kc_session_with_seq_and_instance(
) {
    let (pool, _g) = world().await;
    let r = replica(&pool).await;
    let mut l = PgListener::connect_with(&pool).await.unwrap();
    l.listen("kc_session").await.unwrap();
    let (_, a) = attach(&pool, "c1", r).await;
    let (_, b) = attach(&pool, "c2", r).await;
    assert!(b > a);
    for want in [format!("{a}:c1"), format!("{b}:c2")] {
        let n = tokio::time::timeout(Duration::from_secs(10), l.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(n.payload(), want);
    }
}

#[tokio::test]
async fn current_is_the_highest_attach_seq_of_an_alive_replica() {
    let (pool, _g) = world().await;
    let (r1, r2, stopped, stale) = (
        replica(&pool).await,
        replica(&pool).await,
        replica(&pool).await,
        replica(&pool).await,
    );
    assert!(current(&pool, "c1").await.unwrap().is_none());
    let (s1, _) = attach(&pool, "c1", r1).await;
    assert_eq!(current(&pool, "c1").await.unwrap().unwrap().session_id, s1);
    let (s2, seq2) = attach(&pool, "c1", r2).await;
    let cur = current(&pool, "c1").await.unwrap().unwrap();
    assert_eq!((cur.session_id, cur.attach_seq), (s2, seq2));
    assert_eq!(cur.features, json!({"acks": true}));
    attach(&pool, "c1", stopped).await;
    attach(&pool, "c1", stale).await;
    set_replica(&pool, stopped, "stopped_at", "1 second").await;
    set_replica(&pool, stale, "last_seen_at", "20 seconds").await;
    assert_eq!(current(&pool, "c1").await.unwrap().unwrap().session_id, s2);
    assert!(unregister(&pool, s2).await.unwrap());
    assert!(!unregister(&pool, s2).await.unwrap());
    assert!(!exists(&pool, s2).await.unwrap());
    assert_eq!(current(&pool, "c1").await.unwrap().unwrap().session_id, s1);
}

#[tokio::test]
async fn current_here_lists_only_instances_whose_current_session_is_mine() {
    let (pool, _g) = world().await;
    let (me, peer) = (replica(&pool).await, replica(&pool).await);
    attach(&pool, "c1", me).await;
    attach(&pool, "c2", peer).await;
    attach(&pool, "c2", me).await;
    attach(&pool, "c1", peer).await;
    assert_eq!(current_here(&pool, me).await.unwrap(), vec!["c2"]);
    assert_eq!(current_here(&pool, peer).await.unwrap(), vec!["c1"]);
    set_replica(&pool, peer, "stopped_at", "1 second").await;
    assert_eq!(current_here(&pool, me).await.unwrap(), vec!["c1", "c2"]);
    assert!(current_here(&pool, peer).await.unwrap().is_empty());
}

#[tokio::test]
async fn any_alive_ignores_sessions_of_dead_replicas() {
    let (pool, _g) = world().await;
    let r = replica(&pool).await;
    assert!(!any_alive(&pool, "c1").await.unwrap());
    attach(&pool, "c1", r).await;
    assert!(any_alive(&pool, "c1").await.unwrap());
    assert!(!any_alive(&pool, "c2").await.unwrap());
    set_replica(&pool, r, "last_seen_at", "20 seconds").await;
    assert!(!any_alive(&pool, "c1").await.unwrap());
}

#[tokio::test]
async fn newer_alive_elsewhere_ignores_my_own_and_dead_replicas_rows() {
    let (pool, _g) = world().await;
    let (me, peer, dead) = (
        replica(&pool).await,
        replica(&pool).await,
        replica(&pool).await,
    );
    let (_, mine) = attach(&pool, "c1", me).await;
    let (_, own_newer) = attach(&pool, "c1", me).await;
    assert!(!newer_alive_elsewhere(&pool, "c1", mine, me).await.unwrap());
    attach(&pool, "c1", dead).await;
    set_replica(&pool, dead, "stopped_at", "1 second").await;
    assert!(!newer_alive_elsewhere(&pool, "c1", mine, me).await.unwrap());
    let (_, theirs) = attach(&pool, "c1", peer).await;
    assert!(newer_alive_elsewhere(&pool, "c1", mine, me).await.unwrap());
    assert!(newer_alive_elsewhere(&pool, "c1", own_newer, me)
        .await
        .unwrap());
    assert!(!newer_alive_elsewhere(&pool, "c1", theirs, me)
        .await
        .unwrap());
}

#[tokio::test]
async fn may_fire_is_true_for_the_holder_false_for_a_peer_while_a_session_is_alive() {
    let (pool, _g) = world().await;
    let (me, peer) = (replica(&pool).await, replica(&pool).await);
    attach(&pool, "c1", me).await;
    let long_ago = Utc::now() - Dur::hours(1);
    assert!(may_fire(&pool, "c1", me, Utc::now(), 10).await.unwrap());
    assert!(!may_fire(&pool, "c1", peer, long_ago, 10).await.unwrap());
}

#[tokio::test]
async fn may_fire_with_no_session_is_false_nine_seconds_after_due_and_true_eleven_seconds_after_on_the_database_clock(
) {
    let (pool, _g) = world().await;
    let me = replica(&pool).await;
    let db_now: chrono::DateTime<Utc> = sqlx::query_scalar("SELECT now()")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(!may_fire(&pool, "c1", me, db_now - Dur::seconds(9), 10)
        .await
        .unwrap());
    assert!(may_fire(&pool, "c1", me, db_now - Dur::seconds(11), 10)
        .await
        .unwrap());
    // A session on a dead replica counts as no session.
    attach(&pool, "c1", me).await;
    set_replica(&pool, me, "last_seen_at", "20 seconds").await;
    assert!(may_fire(&pool, "c1", me, db_now - Dur::seconds(11), 10)
        .await
        .unwrap());
}

#[tokio::test]
async fn prune_dead_removes_rows_of_replicas_dead_for_over_75_seconds_or_stopped_over_60_seconds_ago_and_keeps_the_rest(
) {
    let (pool, _g) = world().await;
    let mut ids = Vec::new();
    for (stopped, seen) in [
        (None, "10 seconds"),
        (None, "70 seconds"),
        (None, "80 seconds"),
        (Some("30 seconds"), "31 seconds"),
        (Some("70 seconds"), "71 seconds"),
    ] {
        let r = replica(&pool).await;
        let (s, _) = attach(&pool, "c1", r).await;
        set_replica(&pool, r, "last_seen_at", seen).await;
        if let Some(st) = stopped {
            set_replica(&pool, r, "stopped_at", st).await;
        }
        ids.push(s);
    }
    assert_eq!(prune_dead(&pool, 60).await.unwrap(), 2);
    let mut kept = Vec::new();
    for s in &ids {
        kept.push(exists(&pool, *s).await.unwrap());
    }
    assert_eq!(kept, vec![true, true, false, true, false]);
}

#[tokio::test]
async fn prune_old_keeps_a_replica_row_that_still_has_sessions() {
    let (pool, _g) = world().await;
    let (with, without) = (replica(&pool).await, replica(&pool).await);
    attach(&pool, "c1", with).await;
    for r in [with, without] {
        set_replica(&pool, r, "stopped_at", "10 days").await;
    }
    assert_eq!(prune_old(&pool, 24).await.unwrap(), 1);
    let left: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM coordinator_instance")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(left, vec![with]);
}

#[tokio::test]
async fn unregister_notifies_kc_session_with_the_removed_seq_and_instance_only_when_a_row_went() {
    let (pool, _g) = world().await;
    let r = replica(&pool).await;
    let (s, seq) = attach(&pool, "c1", r).await;
    let mut l = PgListener::connect_with(&pool).await.unwrap();
    l.listen("kc_session").await.unwrap();
    assert!(unregister(&pool, s).await.unwrap());
    let n = tokio::time::timeout(Duration::from_secs(10), l.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(n.payload(), format!("{seq}:c1"));
    assert!(!unregister(&pool, s).await.unwrap());
    assert!(
        tokio::time::timeout(Duration::from_millis(500), l.recv())
            .await
            .is_err(),
        "a second unregister of a missing row notifies nothing"
    );
}

#[tokio::test]
async fn delete_own_except_removes_only_my_rows_outside_the_live_set_and_notifies() {
    let (pool, _g) = world().await;
    let (me, peer) = (replica(&pool).await, replica(&pool).await);
    let (live, _) = attach(&pool, "c1", me).await;
    let (ghost, ghost_seq) = attach(&pool, "c2", me).await;
    let (foreign, _) = attach(&pool, "c1", peer).await;
    let mut l = PgListener::connect_with(&pool).await.unwrap();
    l.listen("kc_session").await.unwrap();
    let gone = delete_own_except(&pool, me, &[live]).await.unwrap();
    assert_eq!(gone, vec![(ghost_seq, "c2".to_string())]);
    assert!(!exists(&pool, ghost).await.unwrap());
    assert!(exists(&pool, live).await.unwrap() && exists(&pool, foreign).await.unwrap());
    let n = tokio::time::timeout(Duration::from_secs(10), l.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(n.payload(), format!("{ghost_seq}:c2"));
    assert!(delete_own_except(&pool, me, &[live])
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        delete_own_except(&pool, me, &[]).await.unwrap().len(),
        1,
        "an empty live set removes all of mine"
    );
    assert!(exists(&pool, foreign).await.unwrap());
}
