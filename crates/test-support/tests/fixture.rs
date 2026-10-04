use kubeclaw_test_support::{empty_db_url, fresh_db, fresh_db_url};
use sqlx::{Connection, PgConnection};

async fn tables(url: &str) -> i64 {
    let mut c = PgConnection::connect(url).await.unwrap();
    sqlx::query_scalar(
        "SELECT count(*) FROM information_schema.tables WHERE table_schema = 'public'",
    )
    .fetch_one(&mut c)
    .await
    .unwrap()
}

#[tokio::test]
async fn fresh_is_migrated_empty_is_not() {
    let (pool, g) = fresh_db().await;
    assert!(tables(g.url()).await > 10, "fresh db must carry the schema");
    let n: i64 = sqlx::query_scalar(r#"SELECT count(*) FROM "user" WHERE username = 'zzz'"#)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n, 0);
    let (url, _e) = empty_db_url().await;
    assert_eq!(tables(&url).await, 0, "empty db must have no tables");
}

#[tokio::test]
async fn clones_are_isolated_and_dropped_with_their_guard() {
    let (pool_a, ga) = fresh_db().await;
    let (url_b, gb) = fresh_db_url().await;
    sqlx::query(r#"INSERT INTO "user" (username, status) VALUES ('only-in-a', 'active')"#)
        .execute(&pool_a)
        .await
        .unwrap();
    let mut b = PgConnection::connect(&url_b).await.unwrap();
    let n: i64 = sqlx::query_scalar(r#"SELECT count(*) FROM "user" WHERE username = 'only-in-a'"#)
        .fetch_one(&mut b)
        .await
        .unwrap();
    assert_eq!(
        n, 0,
        "a row written to one test database must not appear in another"
    );
    let url_a = ga.url().to_string();
    drop(b);
    drop(gb);
    drop(pool_a);
    drop(ga);
    // Drop is asynchronous and best effort: poll for the database to vanish.
    for _ in 0..100 {
        if PgConnection::connect(&url_a).await.is_err() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("database was not dropped after its guard");
}
