use kubeclaw_coordinator::quota::{check_and_consume, QuotaDecision, QuotaKind};
use kubeclaw_store::PrincipalId;
use sqlx::PgPool;
use testcontainers_modules::{postgres::Postgres, testcontainers::runners::AsyncRunner};
use uuid::Uuid;

async fn test_pool() -> (
    PgPool,
    testcontainers_modules::testcontainers::ContainerAsync<Postgres>,
) {
    let container = Postgres::default()
        .start()
        .await
        .expect("start postgres container");
    let port = container
        .get_host_port_ipv4(5432)
        .await
        .expect("mapped port");
    let url = format!("postgres://postgres:postgres@127.0.0.1:{port}/postgres");
    let pool = PgPool::connect(&url)
        .await
        .expect("connect to test postgres");
    kubeclaw_store::run_migrations(&pool)
        .await
        .expect("run migrations");
    (pool, container)
}

async fn insert_user(pool: &PgPool, username: &str) -> PrincipalId {
    let id = Uuid::new_v4();
    sqlx::query(
        r#"INSERT INTO "user" (id, username, email, status) VALUES ($1, $2, $3, 'active')"#,
    )
    .bind(id)
    .bind(username)
    .bind(format!("{username}@example.com"))
    .execute(pool)
    .await
    .expect("insert user");
    PrincipalId(id)
}

async fn insert_channel(pool: &PgPool, id: &str) {
    let ty = format!("{id}-type");
    sqlx::query("INSERT INTO channel_manifest (type, image, credential_mode, verification, features) VALUES ($1, $2, 'brokered', 'none', '{}'::jsonb)")
        .bind(&ty).bind(format!("registry.example/chan@sha256:{}", "0".repeat(64)))
        .execute(pool).await.expect("insert channel_manifest");
    sqlx::query("INSERT INTO channel_instance (id, type, config, credential_ref) VALUES ($1, $2, '{}'::jsonb, NULL)")
        .bind(id)
        .bind(&ty)
        .execute(pool)
        .await
        .expect("insert channel_instance");
}

async fn insert_principal_bucket(
    pool: &PgPool,
    principal: Uuid,
    kind: &str,
    tokens: f64,
    capacity: f64,
    refill_per_second: f64,
) {
    sqlx::query(
        "INSERT INTO quota_bucket (principal, channel_instance_id, kind, tokens, capacity, refill_per_second, updated_at) \
         VALUES ($1, NULL, $2, $3::float8::numeric, $4::float8::numeric, $5::float8::numeric, now())",
    )
    .bind(principal).bind(kind).bind(tokens).bind(capacity).bind(refill_per_second)
    .execute(pool).await.expect("insert principal quota_bucket");
}

async fn insert_channel_bucket(
    pool: &PgPool,
    channel_instance: &str,
    kind: &str,
    tokens: f64,
    capacity: f64,
    refill_per_second: f64,
) {
    sqlx::query(
        "INSERT INTO quota_bucket (principal, channel_instance_id, kind, tokens, capacity, refill_per_second, updated_at) \
         VALUES (NULL, $1, $2, $3::float8::numeric, $4::float8::numeric, $5::float8::numeric, now())",
    )
    .bind(channel_instance).bind(kind).bind(tokens).bind(capacity).bind(refill_per_second)
    .execute(pool).await.expect("insert channel quota_bucket");
}

async fn read_principal_tokens(pool: &PgPool, principal: Uuid, kind: &str) -> f64 {
    sqlx::query_scalar(
        "SELECT tokens::float8 FROM quota_bucket WHERE principal = $1 AND kind = $2 AND channel_instance_id IS NULL",
    )
    .bind(principal)
    .bind(kind)
    .fetch_one(pool)
    .await
    .expect("read principal bucket")
}

#[tokio::test]
async fn exhausting_one_kind_bucket_denies_only_that_kind_for_that_principal() {
    let (pool, _container) = test_pool().await;
    let alice = insert_user(&pool, "alice").await;
    insert_principal_bucket(&pool, alice.0, "tool_invocation", 1.0, 1.0, 0.0).await;
    insert_principal_bucket(&pool, alice.0, "llm_turn", 5.0, 5.0, 0.0).await;

    assert_eq!(
        check_and_consume(&pool, &alice, None, QuotaKind::ToolInvocation)
            .await
            .unwrap(),
        QuotaDecision::Allow
    );
    match check_and_consume(&pool, &alice, None, QuotaKind::ToolInvocation)
        .await
        .unwrap()
    {
        QuotaDecision::Exceeded { .. } => {}
        QuotaDecision::Allow => {
            panic!("a zero-refill bucket with capacity 1 must deny its second consumption")
        }
        QuotaDecision::AnonymousDenied => {
            panic!("alice is a named principal, not the anonymous fail-closed carve-out")
        }
    }

    // Positive control: a different kind, with its own untouched bucket,
    // is unaffected by tool_invocation's exhaustion.
    assert_eq!(
        check_and_consume(&pool, &alice, None, QuotaKind::LlmTurn)
            .await
            .unwrap(),
        QuotaDecision::Allow
    );
}

#[tokio::test]
async fn a_missing_bucket_is_unrestricted_while_an_existing_bucket_for_the_same_principal_is_enforced(
) {
    let (pool, _container) = test_pool().await;
    let bob = insert_user(&pool, "bob").await;
    // No bucket at all for ScheduleCreate: must never deny.
    for _ in 0..5 {
        assert_eq!(
            check_and_consume(&pool, &bob, None, QuotaKind::ScheduleCreate)
                .await
                .unwrap(),
            QuotaDecision::Allow
        );
    }

    // A real bucket for ScheduleFire on the same principal, by contrast,
    // must be enforced -- proving the unrestricted result above is because
    // no bucket exists, not because ScheduleCreate/ScheduleFire are
    // special-cased as always-allowed.
    insert_principal_bucket(&pool, bob.0, "schedule_fire", 1.0, 1.0, 0.0).await;
    assert_eq!(
        check_and_consume(&pool, &bob, None, QuotaKind::ScheduleFire)
            .await
            .unwrap(),
        QuotaDecision::Allow
    );
    match check_and_consume(&pool, &bob, None, QuotaKind::ScheduleFire)
        .await
        .unwrap()
    {
        QuotaDecision::Exceeded { .. } => {}
        QuotaDecision::Allow => panic!("an exhausted, zero-refill schedule_fire bucket must deny"),
        QuotaDecision::AnonymousDenied => {
            panic!("bob is a named principal, not the anonymous fail-closed carve-out")
        }
    }
}

#[tokio::test]
async fn a_spammy_channel_bucket_cannot_exhaust_a_principals_own_budget_and_denial_is_atomic() {
    let (pool, _container) = test_pool().await;
    let carol = insert_user(&pool, "carol").await;
    insert_channel(&pool, "chan-spam").await;
    insert_principal_bucket(&pool, carol.0, "tool_invocation", 100.0, 100.0, 0.0).await;
    insert_channel_bucket(&pool, "chan-spam", "tool_invocation", 1.0, 1.0, 0.0).await;

    assert_eq!(
        check_and_consume(&pool, &carol, Some("chan-spam"), QuotaKind::ToolInvocation)
            .await
            .unwrap(),
        QuotaDecision::Allow
    );
    assert_eq!(
        read_principal_tokens(&pool, carol.0, "tool_invocation").await,
        99.0
    );

    // The channel bucket is now exhausted; the whole check must deny even
    // though carol's own bucket still has 99 tokens left.
    match check_and_consume(&pool, &carol, Some("chan-spam"), QuotaKind::ToolInvocation)
        .await
        .unwrap()
    {
        QuotaDecision::Exceeded { .. } => {}
        QuotaDecision::Allow => {
            panic!("an exhausted channel bucket must deny even a well-funded principal")
        }
        QuotaDecision::AnonymousDenied => {
            panic!("carol is a named principal, not the anonymous fail-closed carve-out")
        }
    }
    // Positive control for atomicity: the denied call must not have
    // partially consumed carol's own bucket. Still 99, not 98.
    assert_eq!(
        read_principal_tokens(&pool, carol.0, "tool_invocation").await,
        99.0
    );
}
