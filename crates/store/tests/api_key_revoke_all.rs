//! `revoke_all_as` against a concurrent key creation (programme O2): a key is either revoked or created after the revoke committed.

use std::time::Duration;

use kubeclaw_store::api_key::{self, CreateOutcome};
use uuid::Uuid;

async fn user(pool: &sqlx::PgPool, name: &str) -> Uuid {
    sqlx::query_scalar(r#"INSERT INTO "user" (username) VALUES ($1) RETURNING id"#)
        .bind(name)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn live(pool: &sqlx::PgPool, user: Uuid) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM admin_api_key WHERE user_id = $1 AND revoked_at IS NULL",
    )
    .bind(user)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn a_revoke_waits_for_a_key_being_created_and_then_revokes_it() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (alice, actor) = (user(&pool, "alice").await, user(&pool, "root").await);
    // A key creation in flight: its insert is done, its transaction not committed.
    let mut tx = pool.begin().await.unwrap();
    sqlx::query(r#"SELECT 1 FROM "user" WHERE id = $1 FOR SHARE"#)
        .bind(alice)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO admin_api_key (user_id, name, key_hash, prefix) VALUES ($1, 'k', 'h', 'p')",
    )
    .bind(alice)
    .execute(&mut *tx)
    .await
    .unwrap();
    let p = pool.clone();
    let revoke = tokio::spawn(async move {
        api_key::revoke_all_as(&p, alice, "alice", actor)
            .await
            .unwrap()
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !revoke.is_finished(),
        "the revoke must wait for the creation, not read the keys without it"
    );
    tx.commit().await.unwrap();
    assert_eq!(
        revoke.await.unwrap(),
        1,
        "the key created before the revoke committed is revoked by it"
    );
    assert_eq!(live(&pool, alice).await, 0);
}

#[tokio::test]
async fn a_creation_waits_for_a_revoke_in_progress_and_survives_it() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let alice = user(&pool, "alice").await;
    let mut tx = pool.begin().await.unwrap();
    sqlx::query(r#"SELECT 1 FROM "user" WHERE id = $1 FOR UPDATE"#)
        .bind(alice)
        .execute(&mut *tx)
        .await
        .unwrap();
    let p = pool.clone();
    let create =
        tokio::spawn(async move { api_key::create(&p, alice, "late", None).await.unwrap() });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !create.is_finished(),
        "a creation takes at least FOR SHARE on the user row"
    );
    tx.commit().await.unwrap();
    assert!(matches!(
        create.await.unwrap(),
        CreateOutcome::Created { .. }
    ));
    assert_eq!(
        live(&pool, alice).await,
        1,
        "created after the revoke committed, so live"
    );
}

#[tokio::test]
async fn racing_creations_and_revokes_leave_every_key_either_revoked_or_counted_after_the_last_revoke(
) {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (alice, actor) = (user(&pool, "alice").await, user(&pool, "root").await);
    for round in 0..15 {
        let name = format!("k{round}");
        let (made, revoked) = tokio::join!(
            api_key::create(&pool, alice, &name, None),
            api_key::revoke_all_as(&pool, alice, "alice", actor)
        );
        assert!(matches!(made.unwrap(), CreateOutcome::Created { .. }));
        revoked.unwrap();
        // Whatever the interleaving, a final revoke leaves no live key (nothing is half-created).
        api_key::revoke_all_as(&pool, alice, "alice", actor)
            .await
            .unwrap();
        assert_eq!(live(&pool, alice).await, 0, "round {round}");
    }
}
