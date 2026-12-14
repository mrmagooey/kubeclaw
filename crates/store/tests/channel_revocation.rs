//! Credential revocation signals (migration 0117, HA-D18): `credential_generation`, `kc_revoke` from rotate and delete, and
//! `credential_states`.

use kubeclaw_store::channel_outbound::{enqueue_frame, FrameKind, NewFrame};
use kubeclaw_store::channel_session::{register, NewSession};
use kubeclaw_store::coordinator_instance::{register as register_replica, NewInstance};
use kubeclaw_store::registry::{
    credential_states, delete_channel_instance, rotate_channel_instance_credential,
};
use kubeclaw_test_support::fixtures::insert_channel;
use serde_json::json;
use sqlx::postgres::{PgListener, PgPoolOptions};
use sqlx::PgPool;
use std::time::Duration;
use uuid::Uuid;

async fn world() -> (PgPool, kubeclaw_test_support::Guard, PgListener) {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "c1", "none").await;
    insert_channel(&pool, "c2", "none").await;
    let mut l = PgListener::connect_with(&pool).await.unwrap();
    l.listen("kc_revoke").await.unwrap();
    (pool, g, l)
}

async fn heard(pool: &PgPool, l: &mut PgListener) -> Vec<String> {
    sqlx::query("SELECT pg_notify('kc_revoke', 'sentinel')")
        .execute(pool)
        .await
        .unwrap();
    let mut out = Vec::new();
    loop {
        let n = tokio::time::timeout(Duration::from_secs(10), l.recv())
            .await
            .unwrap()
            .unwrap();
        if n.payload() == "sentinel" {
            return out;
        }
        out.push(n.payload().to_string());
    }
}

async fn generation(pool: &PgPool, id: &str) -> i64 {
    sqlx::query_scalar("SELECT credential_generation FROM channel_instance WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn rotate_bumps_the_generation_and_notifies_kc_revoke_in_the_transaction() {
    let (pool, _g, mut l) = world().await;
    assert!(rotate_channel_instance_credential(&pool, "c1")
        .await
        .unwrap()
        .is_some());
    assert_eq!(generation(&pool, "c1").await, 1);
    assert!(rotate_channel_instance_credential(&pool, "c1")
        .await
        .unwrap()
        .is_some());
    assert_eq!(generation(&pool, "c1").await, 2);
    assert_eq!(generation(&pool, "c2").await, 0);
    assert_eq!(heard(&pool, &mut l).await, vec!["c1", "c1"]);
    assert!(rotate_channel_instance_credential(&pool, "nope")
        .await
        .unwrap()
        .is_none());
    assert!(heard(&pool, &mut l).await.is_empty());
}

#[tokio::test]
async fn a_rolled_back_rotate_notifies_nothing() {
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let pool = PgPool::connect(&url).await.unwrap();
    insert_channel(&pool, "c1", "none").await;
    let mut l = PgListener::connect_with(&pool).await.unwrap();
    l.listen("kc_revoke").await.unwrap();
    // A held row lock makes the rotate's UPDATE hit the 500 ms statement timeout: the transaction is dropped and rolls back.
    let impatient = PgPoolOptions::new()
        .max_connections(2)
        .after_connect(|conn, _| {
            Box::pin(async move {
                sqlx::query("SET statement_timeout = '500ms'")
                    .execute(conn)
                    .await?;
                Ok(())
            })
        })
        .connect(&url)
        .await
        .unwrap();
    let mut holder = pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM channel_instance WHERE id = 'c1' FOR UPDATE")
        .execute(&mut *holder)
        .await
        .unwrap();
    assert!(rotate_channel_instance_credential(&impatient, "c1")
        .await
        .is_err());
    holder.rollback().await.unwrap();
    assert!(heard(&pool, &mut l).await.is_empty());
    assert_eq!(generation(&pool, "c1").await, 0);
}

#[tokio::test]
async fn delete_notifies_kc_revoke_and_cascades_sessions_and_outbound_rows() {
    let (pool, _g, mut l) = world().await;
    let replica = Uuid::new_v4();
    register_replica(
        &pool,
        &NewInstance {
            id: replica,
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
    register(
        &pool,
        &NewSession {
            session_id: Uuid::new_v4(),
            channel_instance_id: "c1",
            instance: replica,
            features: json!({}),
            credential_hash: "h",
        },
    )
    .await
    .unwrap();
    kubeclaw_store::conversation::load_or_create_conversation(&pool, "c1", "room")
        .await
        .unwrap();
    let mut conn = pool.acquire().await.unwrap();
    enqueue_frame(
        &mut conn,
        &NewFrame {
            instance: "c1",
            turn_id: "t1",
            kind: FrameKind::Start,
            conversation_ref: "room",
            frame: b"x",
            redeliver: false,
            require_session: false,
            require_approvals: false,
            origin_session: None,
        },
    )
    .await
    .unwrap();
    drop(conn);
    assert!(delete_channel_instance(&pool, "c1").await.unwrap());
    for table in ["channel_session", "channel_outbound"] {
        let n: i64 = sqlx::query_scalar(&format!("SELECT count(*) FROM {table}"))
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(n, 0, "{table}");
    }
    assert!(!delete_channel_instance(&pool, "c1").await.unwrap());
    assert_eq!(heard(&pool, &mut l).await, vec!["c1"]);
}

#[tokio::test]
async fn credential_states_returns_one_row_per_existing_instance() {
    let (pool, _g, _l) = world().await;
    rotate_channel_instance_credential(&pool, "c2")
        .await
        .unwrap();
    let hash: Option<String> =
        sqlx::query_scalar("SELECT credential_ref FROM channel_instance WHERE id = 'c2'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(hash.is_some());
    let states = credential_states(&pool, &["c2".into(), "c1".into(), "missing".into()])
        .await
        .unwrap();
    assert_eq!(
        states,
        vec![("c1".to_string(), None, 0), ("c2".to_string(), hash, 1)]
    );
    assert!(credential_states(&pool, &[]).await.unwrap().is_empty());
}
