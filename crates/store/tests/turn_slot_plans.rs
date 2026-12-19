//! Index use of the slot predicates (HA R7 fix wave I2): `occupied`, `holding` (the admission count) and `delete_for_conversation`
//! must not seq-scan `turn` once it holds many ended rows.

use sqlx::{Executor, PgPool};
use uuid::Uuid;

const INSTANCE_KEY: &str = "conv-0";

async fn seeded() -> (PgPool, kubeclaw_test_support::Guard) {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    kubeclaw_test_support::fixtures::insert_channel(&pool, "c1", "none").await;
    let user = kubeclaw_test_support::fixtures::insert_user(&pool, "alice", None, "active").await;
    sqlx::query(
        "INSERT INTO turn (id, kind, channel_instance_id, conversation_ref, principal_id, payload, state, end_reason, owner_instance, \
                           lease_until, created_at, started_at, ended_at) \
         SELECT gen_random_uuid(), 'inbound', 'c1', 'conv-' || (g % 500), $1, '{\"text\":\"hi\"}'::jsonb, 'ended', 'completed', $2, \
                now(), now(), now(), now() \
         FROM generate_series(1, 40000) g",
    )
    .bind(user)
    .bind(Uuid::from_u128(1))
    .execute(&pool)
    .await
    .unwrap();
    // Live rows on many other keys: a plan that walks the unfinished rows instead of the key is as bad as a seq scan.
    sqlx::query(
        "INSERT INTO turn (id, kind, channel_instance_id, conversation_ref, principal_id, payload, state, owner_instance, lease_until, \
                           created_at, started_at) \
         SELECT gen_random_uuid(), 'inbound', 'c1', 'live-' || g, $1, '{\"text\":\"hi\"}'::jsonb, 'running', $2, now() + interval '1 minute', now(), now() FROM generate_series(1, 3000) g",
    )
    .bind(user)
    .bind(Uuid::from_u128(1))
    .execute(&pool)
    .await
    .unwrap();
    pool.execute("ANALYZE turn").await.unwrap();
    (pool, g)
}

async fn plan(pool: &PgPool, sql: &str) -> String {
    let mut tx = pool.begin().await.unwrap();
    // The statements bind $1/$2/$3 in production; inline literals give the planner the custom-plan view.
    let json: serde_json::Value = sqlx::query_scalar(&format!("EXPLAIN (FORMAT JSON) {sql}"))
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    json.to_string()
}

fn assert_indexed(name: &str, plan: &str) {
    println!("{name}: {plan}");
    assert!(
        !plan.contains("\"Seq Scan\"") || !plan.contains("\"Relation Name\":\"turn\""),
        "{name} seq-scans turn: {plan}"
    );
    // The scan of `turn` must be keyed on the conversation, not an index walked whole and filtered.
    assert!(
        plan.contains("\"Index Cond\":\"((channel_instance_id = 'c1'::text) AND (conversation_ref = 'conv-0'::text)"),
        "{name} does not look the key up in an index: {plan}"
    );
}

#[tokio::test]
async fn the_occupied_query_uses_an_index() {
    let (pool, _g) = seeded().await;
    let sql = kubeclaw_store::turn_slot::OCCUPIED_SQL
        .replace("$1", "'c1'")
        .replace("$2", &format!("'{INSTANCE_KEY}'"));
    assert_indexed("occupied", &plan(&pool, &sql).await);
}

#[tokio::test]
async fn the_holding_query_uses_an_index() {
    let (pool, _g) = seeded().await;
    let sql = kubeclaw_store::turn_slot::HOLDING_SQL
        .replace("$1", "'c1'")
        .replace("$2", &format!("'{INSTANCE_KEY}'"))
        .replace("$3", &format!("'{}'::uuid", Uuid::nil()))
        .replace("$4", "NULL::text");
    assert_indexed("holding", &plan(&pool, &sql).await);
}

#[tokio::test]
async fn the_delete_for_conversation_query_uses_an_index() {
    let (pool, _g) = seeded().await;
    let sql = kubeclaw_store::turn::DELETE_FOR_CONVERSATION_SQL
        .replace("$1", "'c1'")
        .replace("$2", &format!("'{INSTANCE_KEY}'"))
        .replace("$3", &format!("'{}'::uuid", Uuid::new_v4()));
    assert_indexed("delete_for_conversation", &plan(&pool, &sql).await);
}
