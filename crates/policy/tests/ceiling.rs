use kubeclaw_policy::{AuthzRequest, Decision, PolicyEngine, ResourceRef, SqlPolicyEngine, Verb};
use kubeclaw_store::{ChannelInstanceId, PrincipalId};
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

async fn insert_group(pool: &PgPool, name: &str) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(r#"INSERT INTO "group" (id, name) VALUES ($1, $2)"#)
        .bind(id)
        .bind(name)
        .execute(pool)
        .await
        .expect("insert group");
    id
}

async fn add_group_member(pool: &PgPool, group_id: Uuid, user_id: Uuid) {
    sqlx::query("INSERT INTO group_member (group_id, user_id) VALUES ($1, $2)")
        .bind(group_id)
        .bind(user_id)
        .execute(pool)
        .await
        .expect("insert group_member");
}

async fn grant_role(
    pool: &PgPool,
    subject_kind: &str,
    subject_id: &str,
    verb: &str,
    resource: &str,
) {
    let role_id = Uuid::new_v4();
    sqlx::query("INSERT INTO role (id, name) VALUES ($1, $2)")
        .bind(role_id)
        .bind(format!("test-role-{role_id}"))
        .execute(pool)
        .await
        .expect("insert role");
    sqlx::query("INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, $2, $3)")
        .bind(role_id)
        .bind(verb)
        .bind(resource)
        .execute(pool)
        .await
        .expect("insert role_permission");
    sqlx::query("INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, $2, $3)")
        .bind(role_id)
        .bind(subject_kind)
        .bind(subject_id)
        .execute(pool)
        .await
        .expect("insert role_binding");
}

#[tokio::test]
async fn ceiling_narrows_but_never_widens_and_every_decision_is_audited() {
    let (pool, _container) = test_pool().await;

    let alice = insert_user(&pool, "alice").await;
    let bob_unbound = insert_user(&pool, "bob").await; // no role_binding at all: anonymous-equivalent

    // Alice has a broad, direct grant: any tool, invoke.
    grant_role(&pool, "user", &alice.0.to_string(), "invoke", "tool:*").await;

    // The "slack-prod" channel instance's ceiling only permits web_search.
    grant_role(
        &pool,
        "channel_instance",
        "slack-prod",
        "invoke",
        "tool:web_search",
    )
    .await;

    let engine = SqlPolicyEngine::new(pool.clone());

    // No channel context: Alice's own grant applies unnarrowed.
    let unnarrowed = engine
        .authorize(&AuthzRequest {
            principal: PrincipalId(alice.0),
            verb: Verb::Invoke,
            resource: ResourceRef("tool:file_write".to_string()),
            channel: None,
        })
        .await
        .expect("authorize");
    assert_eq!(unnarrowed, Decision::Allow);

    // Same request, through the slack-prod channel: the ceiling narrows
    // Alice's tool:* down to tool:web_search only. file_write is denied
    // even though Alice's own grant would allow it outside this channel.
    let narrowed = engine
        .authorize(&AuthzRequest {
            principal: PrincipalId(alice.0),
            verb: Verb::Invoke,
            resource: ResourceRef("tool:file_write".to_string()),
            channel: Some(ChannelInstanceId("slack-prod".to_string())),
        })
        .await
        .expect("authorize");
    match narrowed {
        Decision::Deny { .. } => {}
        Decision::Allow => panic!("channel ceiling must narrow, not widen"),
    }

    // web_search survives the same ceiling.
    let allowed_through_channel = engine
        .authorize(&AuthzRequest {
            principal: PrincipalId(alice.0),
            verb: Verb::Invoke,
            resource: ResourceRef("tool:web_search".to_string()),
            channel: Some(ChannelInstanceId("slack-prod".to_string())),
        })
        .await
        .expect("authorize");
    assert_eq!(allowed_through_channel, Decision::Allow);

    // Bob has no role_binding of any kind. He must get nothing, even
    // through a channel whose ceiling is permissive.
    let bob_denied = engine
        .authorize(&AuthzRequest {
            principal: PrincipalId(bob_unbound.0),
            verb: Verb::Invoke,
            resource: ResourceRef("tool:web_search".to_string()),
            channel: Some(ChannelInstanceId("slack-prod".to_string())),
        })
        .await
        .expect("authorize");
    match bob_denied {
        Decision::Deny { reason } => assert!(!reason.is_empty()),
        Decision::Allow => panic!("a principal with no grants must never be allowed anything"),
    }

    // Every one of the four calls above wrote an audit row: 2 allow, 2 deny.
    let allow_count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE verdict = 'allow'")
            .fetch_one(&pool)
            .await
            .expect("count allow audit rows");
    let deny_count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE verdict = 'deny'")
            .fetch_one(&pool)
            .await
            .expect("count deny audit rows");
    assert_eq!(allow_count, 2);
    assert_eq!(deny_count, 2);
}

// Carol has no direct role_binding at all -- her only path to a grant is
// membership in a group that itself holds a role_binding. This exercises
// the `OR (subject_kind = 'group' ...)` half of
// `load_user_and_group_grants`, which nothing else in this suite covers:
// deleting that clause would leave every other test in this file green.
// It also round-trips a `Uuid` through `to_string()` on the Rust side and
// `::text` in the SQL `WITH user_groups` CTE -- if those two textual forms
// ever disagreed, this would look exactly like "the user has no grants"
// instead of failing loudly.
#[tokio::test]
async fn group_membership_grants_access_with_no_direct_grant() {
    let (pool, _container) = test_pool().await;

    let carol = insert_user(&pool, "carol").await;
    let group_id = insert_group(&pool, "engineers").await;
    add_group_member(&pool, group_id, carol.0).await;

    // The grant is bound to the group, never to Carol directly.
    grant_role(
        &pool,
        "group",
        &group_id.to_string(),
        "invoke",
        "tool:web_search",
    )
    .await;

    let engine = SqlPolicyEngine::new(pool.clone());

    let decision = engine
        .authorize(&AuthzRequest {
            principal: PrincipalId(carol.0),
            verb: Verb::Invoke,
            resource: ResourceRef("tool:web_search".to_string()),
            channel: None,
        })
        .await
        .expect("authorize");
    assert_eq!(decision, Decision::Allow);

    let allow_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM authz_audit WHERE principal = $1 AND verdict = 'allow'",
    )
    .bind(carol.0)
    .fetch_one(&pool)
    .await
    .expect("count allow audit rows for carol");
    assert_eq!(allow_count, 1);
}

// "empty-channel" has zero role_binding rows of any kind. Per the doc
// comment on `load_channel_ceiling`, an unbound channel must ceiling every
// principal down to nothing -- fail closed, not "no restriction" -- even
// though Dave holds the grant directly and would be allowed with no
// channel context at all.
#[tokio::test]
async fn empty_channel_ceiling_denies_even_a_direct_grant() {
    let (pool, _container) = test_pool().await;

    let dave = insert_user(&pool, "dave").await;
    grant_role(
        &pool,
        "user",
        &dave.0.to_string(),
        "invoke",
        "tool:web_search",
    )
    .await;

    let engine = SqlPolicyEngine::new(pool.clone());

    let decision = engine
        .authorize(&AuthzRequest {
            principal: PrincipalId(dave.0),
            verb: Verb::Invoke,
            resource: ResourceRef("tool:web_search".to_string()),
            channel: Some(ChannelInstanceId("empty-channel".to_string())),
        })
        .await
        .expect("authorize");
    match decision {
        Decision::Deny { .. } => {}
        Decision::Allow => panic!("an unbound channel ceiling must deny, not allow"),
    }

    let deny_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM authz_audit WHERE principal = $1 AND verdict = 'deny'",
    )
    .bind(dave.0)
    .fetch_one(&pool)
    .await
    .expect("count deny audit rows for dave");
    assert_eq!(deny_count, 1);
}
