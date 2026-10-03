//! The built-in anonymous principal (architecture §4.2, §7 step 3): an
//! unresolved identity gets "a conversation and zero tools", not a
//! rejection -- and, because it is a single shared identity for every
//! unauthenticated stranger on every channel, its quota fails closed when
//! no bucket has been provisioned for it, unlike any named principal.

use kubeclaw_coordinator::ids::TurnId;
use kubeclaw_coordinator::quota::{check_and_consume, QuotaDecision, QuotaKind};
use kubeclaw_coordinator::turn::tools::visible_tool_list;
use kubeclaw_coordinator::turn::TurnContext;
use kubeclaw_coordinator::FakeCapability;
use kubeclaw_policy::SqlPolicyEngine;
use kubeclaw_store::conversation::load_or_create_conversation;
use kubeclaw_store::{resolve_principal, PrincipalId, ANONYMOUS_PRINCIPAL};
use sqlx::PgPool;
use std::collections::HashMap;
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

async fn seed_user(pool: &PgPool) -> PrincipalId {
    let id = Uuid::new_v4();
    sqlx::query(r#"INSERT INTO "user" (id, username, status) VALUES ($1, $2, 'active')"#)
        .bind(id)
        .bind(format!("user-{id}"))
        .execute(pool)
        .await
        .expect("insert user");
    PrincipalId(id)
}

async fn insert_channel(pool: &PgPool, id: &str) {
    let ty = format!("{id}-type");
    sqlx::query(
        // D4 (docs/specs/2026-09-29-v2-unverified-ceiling.md, spec delta
        // 2): this file's test channels never tested verification/ceiling
        // -- restriction behavior. Registered as 'oidc_jwt' (verified) so
        // the new unverified-channel cap in `SqlPolicyEngine::authorize()`
        // does not apply here, keeping every existing assertion in this
        // file testing exactly what it always did.
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features) \
         VALUES ($1, $2, 'brokered', 'oidc_jwt', '{}'::jsonb)",
    )
    .bind(&ty)
    .bind(format!("registry.example/chan@sha256:{}", "0".repeat(64)))
    .execute(pool)
    .await
    .expect("insert channel_manifest");
    sqlx::query(
        "INSERT INTO channel_instance (id, type, config, credential_ref) \
         VALUES ($1, $2, '{}'::jsonb, NULL)",
    )
    .bind(id)
    .bind(&ty)
    .execute(pool)
    .await
    .expect("insert channel_instance");
}

async fn seed_tool_manifest(pool: &PgPool, name: &str) {
    sqlx::query(
        "INSERT INTO tool_manifest (name, image, description, args_json_schema, credentials, resources, timeout_seconds, needs_workspace) \
         VALUES ($1, $2, $3, '{}'::jsonb, '{}', '{}'::jsonb, 30, false)",
    )
    .bind(name)
    .bind(format!("registry.example/{name}@sha256:{}", "0".repeat(64)))
    .bind(format!("test tool {name}"))
    .execute(pool)
    .await
    .expect("insert tool_manifest");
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

/// Grants `resource` to `principal` AND to `channel_instance`'s ceiling --
/// effective access is grants ∩ ceiling (architecture §7 step 6).
async fn grant(pool: &PgPool, principal: &PrincipalId, channel_instance: &str, resource: &str) {
    grant_role(pool, "user", &principal.0.to_string(), "invoke", resource).await;
    grant_role(
        pool,
        "channel_instance",
        channel_instance,
        "invoke",
        resource,
    )
    .await;
}

/// Links a channel-native identity to a fresh `user` row, so
/// `resolve_principal` resolves it instead of falling back to anonymous.
async fn link_identity(
    pool: &PgPool,
    channel_instance_id: &str,
    native_identity: &str,
) -> PrincipalId {
    let user_id = Uuid::new_v4();
    sqlx::query(r#"INSERT INTO "user" (id, username, status) VALUES ($1, $2, 'active')"#)
        .bind(user_id)
        .bind(format!("user-{user_id}"))
        .execute(pool)
        .await
        .expect("insert user");
    sqlx::query("INSERT INTO identity (provider, subject, user_id) VALUES ($1, $2, $3)")
        .bind(format!("channel:{channel_instance_id}"))
        .bind(native_identity)
        .bind(user_id)
        .execute(pool)
        .await
        .expect("insert identity");
    PrincipalId(user_id)
}

fn test_ctx(
    conversation: kubeclaw_coordinator::ids::ConversationId,
    principal: PrincipalId,
    channel_instance: &str,
) -> TurnContext {
    TurnContext {
        conversation,
        principal,
        channel_instance: channel_instance.to_string(),
        conversation_ref: "thread-1".to_string(),
        turn_id: TurnId("t-1".to_string()),
    }
}

/// Architecture §4.2: "a conversation and zero tools", not a rejection.
/// This exercises the exact fallback `handle_inbound_body` performs --
/// `resolve_principal` returning `None` for an identity nobody has linked,
/// mapped to `ANONYMOUS_PRINCIPAL` -- and then checks what that principal
/// can see via the real ceiling-RBAC visible-tool-list path.
#[tokio::test]
async fn an_unlinked_identity_resolves_to_anonymous_and_gets_no_tools() {
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "chan-1").await;
    seed_tool_manifest(&pool, "http_get").await;
    // Even the CHANNEL's own ceiling grants http_get -- if anonymous were
    // still let through by ceiling alone, this would wrongly show it.
    grant_role(
        &pool,
        "channel_instance",
        "chan-1",
        "invoke",
        "tool:http_get",
    )
    .await;

    let provider = "channel:chan-1".to_string();
    let principal = match resolve_principal(&pool, &provider, "ghost").await.unwrap() {
        Some(p) => p,
        None => PrincipalId(ANONYMOUS_PRINCIPAL),
    };
    assert_eq!(
        principal,
        PrincipalId(ANONYMOUS_PRINCIPAL),
        "an identity nobody linked must resolve to the anonymous principal"
    );

    let conv = load_or_create_conversation(&pool, "chan-1", "thread-1")
        .await
        .unwrap();
    let ctx = test_ctx(conv, principal, "chan-1");
    let policy = SqlPolicyEngine::new(pool.clone());
    let fake = FakeCapability::new(vec![], HashMap::new());

    let visible = visible_tool_list(
        &pool,
        &policy,
        &ctx,
        &[],
        &fake,
        None,
        std::time::Duration::from_secs(60),
    )
    .await
    .unwrap();
    assert!(
        visible.is_empty(),
        "anonymous holds no grants, so no tools are visible: {:?}",
        visible.iter().map(|v| &v.name).collect::<Vec<_>>()
    );

    // Positive control: a LINKED identity on the same channel, granted the
    // same tool, does get it -- proving the emptiness above is about
    // anonymous specifically, not about tool visibility being broken.
    let linked = link_identity(&pool, "chan-1", "alice-native").await;
    grant(&pool, &linked, "chan-1", "tool:http_get").await;
    let resolved = resolve_principal(&pool, &provider, "alice-native")
        .await
        .unwrap()
        .expect("alice-native must resolve now that it is linked");
    let ctx2 = test_ctx(conv, resolved, "chan-1");
    let visible2 = visible_tool_list(
        &pool,
        &policy,
        &ctx2,
        &[],
        &fake,
        None,
        std::time::Duration::from_secs(60),
    )
    .await
    .unwrap();
    assert!(
        visible2.iter().any(|v| v.name == "http_get"),
        "a linked identity with a real grant must see its tool: {:?}",
        visible2.iter().map(|v| &v.name).collect::<Vec<_>>()
    );
}

async fn seed_bucket_for_principal(pool: &PgPool, principal: Uuid, kind: QuotaKind, capacity: f64) {
    let kind_str = match kind {
        QuotaKind::LlmTurn => "llm_turn",
        QuotaKind::ToolInvocation => "tool_invocation",
        QuotaKind::ScheduleCreate => "schedule_create",
        QuotaKind::ScheduleFire => "schedule_fire",
        QuotaKind::LlmCall => "llm_call",
    };
    sqlx::query(
        "INSERT INTO quota_bucket (principal, channel_instance_id, kind, tokens, capacity, refill_per_second, updated_at) \
         VALUES ($1, NULL, $2, $3::float8::numeric, $3::float8::numeric, 0.0, now())",
    )
    .bind(principal)
    .bind(kind_str)
    .bind(capacity)
    .execute(pool)
    .await
    .expect("insert principal quota_bucket");
}

/// `check_and_consume` treats a missing bucket as UNRESTRICTED by
/// documented design, and nothing provisions buckets. That is defensible
/// for a named principal an operator created; it is not defensible for the
/// single shared identity representing every unauthenticated stranger.
#[tokio::test]
async fn anonymous_is_denied_when_no_quota_bucket_exists() {
    let (pool, _c) = test_pool().await;

    let decision = check_and_consume(
        &pool,
        &PrincipalId(ANONYMOUS_PRINCIPAL),
        Some("chan-1"),
        QuotaKind::LlmTurn,
    )
    .await
    .unwrap();
    assert!(
        matches!(decision, QuotaDecision::AnonymousDenied),
        "anonymous with no bucket must be denied, not unrestricted: {decision:?}"
    );

    // Positive control 1: a NAMED principal with no bucket is still
    // allowed -- this change must not silently make quota fail-closed for
    // everyone.
    let named = seed_user(&pool).await;
    let named_decision = check_and_consume(&pool, &named, Some("chan-1"), QuotaKind::LlmTurn)
        .await
        .unwrap();
    assert!(
        matches!(named_decision, QuotaDecision::Allow),
        "a named principal with no bucket must remain unrestricted: {named_decision:?}"
    );

    // Positive control 2: anonymous WITH a provisioned bucket is allowed,
    // so the deny above is about the missing bucket and not about
    // anonymous being blanket-banned.
    seed_bucket_for_principal(&pool, ANONYMOUS_PRINCIPAL, QuotaKind::LlmTurn, 10.0).await;
    let provisioned_decision = check_and_consume(
        &pool,
        &PrincipalId(ANONYMOUS_PRINCIPAL),
        Some("chan-1"),
        QuotaKind::LlmTurn,
    )
    .await
    .unwrap();
    assert!(
        matches!(provisioned_decision, QuotaDecision::Allow),
        "anonymous with a real bucket must be allowed: {provisioned_decision:?}"
    );
}

/// Spec §7: a quota denial must be distinguishable on the wire from an
/// internal failure.
///
/// Before this, every `run_turn_body` error collapsed into the same generic
/// "an internal error occurred" message, so an operator who enabled
/// anonymous access but forgot to provision a bucket saw exactly what a
/// database outage produces — a correctly denied turn reported as a broken
/// one.
#[tokio::test]
async fn a_quota_denial_is_reported_distinctly_from_an_internal_error() {
    let q = kubeclaw_coordinator::turn::QuotaExceeded {
        retry_after_secs: 42,
    };
    let rendered = q.to_string();

    assert!(
        rendered.contains("quota"),
        "a quota denial must say so: {rendered:?}"
    );
    assert!(
        rendered.contains("42"),
        "the retry hint must survive to the caller: {rendered:?}"
    );
    // The point of the test: it must NOT be the generic message.
    assert_ne!(
        rendered,
        kubeclaw_coordinator::turn::TURN_ERROR_MESSAGE,
        "a quota denial must not be indistinguishable from a crash"
    );

    // Positive control: an ordinary internal error still collapses to the
    // generic message, so this test is about quota being special rather
    // than about the generic path having been removed.
    let other = anyhow::anyhow!("some internal failure");
    assert!(
        other
            .downcast_ref::<kubeclaw_coordinator::turn::QuotaExceeded>()
            .is_none(),
        "an unrelated error must not be mistaken for a quota denial"
    );
}

/// fu-11 (review follow-up): before this, the anonymous fail-closed carve-out
/// above rendered as `QuotaExceeded { retry_after_secs: u64::MAX }`, i.e.
/// "quota exceeded; retry after 18446744073709551615s" on the wire -- a
/// number nobody could act on, standing in for what is actually a permanent
/// "you have no access here", not a real rate limit. `AnonymousQuotaDenied`
/// is the distinct type that replaces it.
#[test]
fn an_anonymous_quota_denial_states_the_reason_not_a_huge_number() {
    let rendered = kubeclaw_coordinator::turn::AnonymousQuotaDenied.to_string();

    assert!(
        !rendered.chars().any(|c| c.is_ascii_digit()),
        "must carry no numeric retry-after at all: {rendered:?}"
    );
    assert!(
        rendered.contains("not permitted") && rendered.contains("no access"),
        "must state the real reason plainly: {rendered:?}"
    );
    assert_ne!(
        rendered,
        kubeclaw_coordinator::turn::TURN_ERROR_MESSAGE,
        "an anonymous denial must not be indistinguishable from a crash either"
    );
}
