//! The verified sender of an inbound user row (migration 0126), through a real `run_turn`: the column holds the turn's resolved
//! principal and nothing the adapter supplied, and only an inbound human row carries one.
mod common;

use std::sync::Arc;

use common::{done, insert_channel, insert_user, rich_deps, turn_ctx, RecordingSink};
use kubeclaw_coordinator::llm::FakeLlm;
use kubeclaw_coordinator::turn::TurnKind;
use kubeclaw_coordinator::{run_turn, FakeCapability};
use kubeclaw_store::conversation::load_context;
use kubeclaw_store::{PrincipalId, ANONYMOUS_PRINCIPAL};
use uuid::Uuid;

const CHAN: &str = "chan-1";

/// The rows of a conversation as (role, sender_principal_id), in order.
async fn senders(pool: &sqlx::PgPool, conv: Uuid) -> Vec<(String, Option<Uuid>)> {
    sqlx::query_as(
        "SELECT role, sender_principal_id FROM message WHERE conversation_id = $1 ORDER BY id",
    )
    .bind(conv)
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn world() -> (
    sqlx::PgPool,
    kubeclaw_test_support::Guard,
    Arc<kubeclaw_coordinator::TurnDeps>,
) {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, CHAN).await;
    let llm = Arc::new(FakeLlm::scripted(vec![done(), done()]));
    let cap = Arc::new(FakeCapability::new(vec![], Default::default()));
    let deps = Arc::new(rich_deps(
        pool.clone(),
        llm,
        cap,
        Arc::new(RecordingSink::default()),
    ));
    (pool, g, deps)
}

#[tokio::test]
async fn the_sender_is_the_resolved_principal_not_an_adapter_supplied_field() {
    let (pool, _g, deps) = world().await;
    let alice = insert_user(&pool, "alice").await;
    let bob = insert_user(&pool, "bob").await;
    let mut ctx = turn_ctx(&pool, alice, CHAN, "r1").await;
    // Every adapter-supplied field names someone else; only `ctx.principal` is verified.
    ctx.native_identity = Some(bob.0.to_string());
    ctx.native_message_id = Some(bob.0.to_string());
    let conv = ctx.conversation.0;
    run_turn(&deps, ctx, Some("hello".into()), vec![])
        .await
        .unwrap();
    let rows = senders(&pool, conv).await;
    let user: Vec<_> = rows.iter().filter(|(r, _)| r == "user").collect();
    assert_eq!(user.len(), 1, "{rows:?}");
    assert_eq!(user[0].1, Some(alice.0), "{rows:?}");
    let loaded = load_context(&pool, ctx_conv(conv)).await.unwrap();
    let m = loaded
        .messages
        .iter()
        .find(|m| m.sender_principal_id.is_some())
        .expect("loaded sender");
    assert_eq!(m.sender_principal_id, Some(alice.0));
    assert_eq!(m.sender_username.as_deref(), Some("alice"));
}

fn ctx_conv(c: Uuid) -> kubeclaw_coordinator::ids::ConversationId {
    kubeclaw_coordinator::ids::ConversationId(c)
}

#[tokio::test]
async fn an_anonymous_sender_is_stored_as_null() {
    let (pool, _g, deps) = world().await;
    let ctx = turn_ctx(&pool, PrincipalId(ANONYMOUS_PRINCIPAL), CHAN, "r2").await;
    let conv = ctx.conversation.0;
    // The anonymous principal needs its own quota bucket (a missing one is denied), then a normal turn runs and stores its row.
    sqlx::query(
        "INSERT INTO quota_bucket (principal, channel_instance_id, kind, tokens, capacity, refill_per_second, updated_at) \
         VALUES ($1, NULL, 'llm_turn', 10, 10, 0.0, now())",
    )
    .bind(ANONYMOUS_PRINCIPAL)
    .execute(&pool)
    .await
    .unwrap();
    run_turn(&deps, ctx, Some("hi".into()), vec![])
        .await
        .unwrap();
    let rows = senders(&pool, conv).await;
    assert!(rows.iter().any(|(r, _)| r == "user"), "{rows:?}");
    assert!(rows.iter().all(|(_, s)| s.is_none()), "{rows:?}");
}

#[tokio::test]
async fn a_scheduled_turn_row_has_no_sender_and_assistant_rows_never_do() {
    let (pool, _g, deps) = world().await;
    let alice = insert_user(&pool, "alice").await;
    let mut ctx = turn_ctx(&pool, alice, CHAN, "r3").await;
    ctx.kind = TurnKind::Scheduled;
    let conv = ctx.conversation.0;
    run_turn(&deps, ctx, Some("daily report".into()), vec![])
        .await
        .unwrap();
    let rows = senders(&pool, conv).await;
    assert!(rows.iter().any(|(r, _)| r == "user"), "{rows:?}");
    assert!(rows.iter().all(|(_, s)| s.is_none()), "{rows:?}");
    // The same principal speaking inbound afterwards is recorded; assistant rows still are not.
    let ctx = turn_ctx(&pool, alice, CHAN, "r3").await;
    run_turn(&deps, ctx, Some("thanks".into()), vec![])
        .await
        .unwrap();
    let rows = senders(&pool, conv).await;
    for (role, s) in &rows {
        assert_eq!(
            s.is_some(),
            role == "user" && *s == Some(alice.0),
            "{rows:?}"
        );
    }
    assert_eq!(
        rows.iter().filter(|(_, s)| s.is_some()).count(),
        1,
        "{rows:?}"
    );
}
