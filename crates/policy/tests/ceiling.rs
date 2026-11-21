use kubeclaw_policy::{AuthzRequest, Decision, PolicyEngine, ResourceRef, SqlPolicyEngine, Verb};
use kubeclaw_store::{ChannelInstanceId, PrincipalId};
use kubeclaw_test_support::fixtures::{widen_attested_ceiling, widen_unverified_ceiling};
use sqlx::PgPool;
use uuid::Uuid;

async fn test_pool() -> (PgPool, kubeclaw_test_support::Guard) {
    kubeclaw_test_support::fresh_db().await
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

/// Registers a real `channel_manifest`/`channel_instance` row pair with
/// the given `verification` -- needed since D4 (spec-delta 1): a channel
/// id with role_binding rows but no backing manifest row is now treated
/// as unverified and capped, which several pre-D4 tests in this file
/// never intended to exercise.
async fn insert_channel(pool: &PgPool, id: &str, verification: &str) {
    let ty = format!("{id}-type");
    sqlx::query(
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features) \
         VALUES ($1, $2, 'brokered', $3, '{}'::jsonb)",
    )
    .bind(&ty)
    .bind(format!("registry.example/chan@sha256:{}", "0".repeat(64)))
    .bind(verification)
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

/// Risk 97 gap-closure (docs/specs/2026-10-01-v2-signed-webhook.md, V9):
/// like `insert_channel`, but for a `signed_webhook`-typed manifest, which
/// (migration 0024's `channel_manifest_verification_config_check`) requires
/// a non-null `verification_config`.
async fn insert_signed_webhook_channel(pool: &PgPool, id: &str) {
    let ty = format!("{id}-type");
    sqlx::query(
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features, verification_config) \
         VALUES ($1, $2, 'brokered', 'signed_webhook', '{}'::jsonb, '{\"signature_header\": \"x-sig\"}'::jsonb)",
    )
    .bind(&ty)
    .bind(format!("registry.example/chan@sha256:{}", "0".repeat(64)))
    .execute(pool)
    .await
    .expect("insert signed_webhook channel_manifest");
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

    // These tests are about ceiling composition, not verification -- D4
    // (spec-delta 1) treats a channel id with no manifest row as
    // unverified/capped, which would otherwise flip this test's
    // `allowed_through_channel` assertion. Registering it as `oidc_jwt`
    // (verified) keeps this test exercising exactly what it always did.
    insert_channel(&pool, "slack-prod", "oidc_jwt").await;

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
            via: None,
            rationale: None,
            agent_run: None,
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
            via: None,
            rationale: None,
            agent_run: None,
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
            via: None,
            rationale: None,
            agent_run: None,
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
            via: None,
            rationale: None,
            agent_run: None,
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
            via: None,
            rationale: None,
            agent_run: None,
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
    // Same reasoning as slack-prod above -- this test's property (an
    // UNBOUND channel denies everything) must hold for a reason that has
    // nothing to do with D4's unverified cap.
    insert_channel(&pool, "empty-channel", "oidc_jwt").await;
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
            via: None,
            rationale: None,
            agent_run: None,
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

/// U1/U2/U6, the core property: an unverified channel's ceiling is
/// intersected with `unverified-ceiling`'s own permissions.
/// `tool:*` bound to the channel; `unverified-ceiling` widened to hold
/// only `tool:a`: `tool:a` is allowed, `tool:b` is denied with the
/// DISTINCT U6 reason (not the ordinary "channel ceiling does not
/// permit").
#[tokio::test]
async fn unverified_ceiling_caps_a_wide_channel_binding_with_the_distinct_deny_reason() {
    let (pool, _c) = test_pool().await;
    let erin = insert_user(&pool, "erin").await;
    grant_role(&pool, "user", &erin.0.to_string(), "invoke", "tool:*").await;
    insert_channel(&pool, "irc-unverified", "none").await;
    grant_role(
        &pool,
        "channel_instance",
        "irc-unverified",
        "invoke",
        "tool:*",
    )
    .await;

    // Migration 0023 seeds unverified-ceiling EMPTY -- widen it directly
    // (this crate has no admin-route access) to hold only tool:a.
    let uc_role_id: uuid::Uuid =
        sqlx::query_scalar("SELECT id FROM role WHERE name = 'unverified-ceiling'")
            .fetch_one(&pool)
            .await
            .expect("unverified-ceiling role must exist (migration 0023)");
    sqlx::query(
        "INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, 'invoke', 'tool:a')",
    )
    .bind(uc_role_id)
    .execute(&pool)
    .await
    .unwrap();

    let engine = SqlPolicyEngine::new(pool.clone());

    let allowed = engine
        .authorize(&AuthzRequest {
            principal: PrincipalId(erin.0),
            verb: Verb::Invoke,
            resource: ResourceRef("tool:a".to_string()),
            channel: Some(ChannelInstanceId("irc-unverified".to_string())),
            via: None,
            rationale: None,
            agent_run: None,
        })
        .await
        .expect("authorize");
    assert_eq!(allowed, Decision::Allow);

    let denied = engine
        .authorize(&AuthzRequest {
            principal: PrincipalId(erin.0),
            verb: Verb::Invoke,
            resource: ResourceRef("tool:b".to_string()),
            channel: Some(ChannelInstanceId("irc-unverified".to_string())),
            via: None,
            rationale: None,
            agent_run: None,
        })
        .await
        .expect("authorize");
    match denied {
        Decision::Deny { reason } => assert!(
            reason.contains("unverified-ceiling"),
            "expected the distinct U6 reason, got: {reason:?}"
        ),
        Decision::Allow => panic!("tool:b must be capped by unverified-ceiling"),
    }

    let reason: String = sqlx::query_scalar(
        "SELECT reason FROM authz_audit WHERE principal = $1 AND verdict = 'deny' ORDER BY id DESC LIMIT 1",
    )
    .bind(erin.0)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(
        reason.contains("unverified-ceiling"),
        "audit row must carry the distinct reason too: {reason:?}"
    );
}

/// Positive control for the test above: the IDENTICAL binding on a
/// VERIFIED (`oidc_jwt`) instance is NOT capped -- tool:b is allowed.
#[tokio::test]
async fn the_same_wide_binding_on_a_verified_instance_is_not_capped() {
    let (pool, _c) = test_pool().await;
    let frank = insert_user(&pool, "frank").await;
    grant_role(&pool, "user", &frank.0.to_string(), "invoke", "tool:*").await;
    insert_channel(&pool, "web-verified", "oidc_jwt").await;
    grant_role(
        &pool,
        "channel_instance",
        "web-verified",
        "invoke",
        "tool:*",
    )
    .await;

    let engine = SqlPolicyEngine::new(pool.clone());
    let decision = engine
        .authorize(&AuthzRequest {
            principal: PrincipalId(frank.0),
            verb: Verb::Invoke,
            resource: ResourceRef("tool:b".to_string()),
            channel: Some(ChannelInstanceId("web-verified".to_string())),
            via: None,
            rationale: None,
            agent_run: None,
        })
        .await
        .expect("authorize");
    assert_eq!(decision, Decision::Allow);
}

/// V9 (docs/specs/2026-10-01-v2-signed-webhook.md): a `signed_webhook`
/// channel is NOT capped by the unverified ceiling -- same shape as
/// `the_same_wide_binding_on_a_verified_instance_is_not_capped` above, but
/// for the new scheme. Positive control for the cap itself, in the SAME
/// test so it can't pass vacuously: a sibling `none`-verification channel,
/// given the identical wide binding, IS still capped -- proving the
/// allow-list widening is specific to `signed_webhook`, not a general
/// loosening of the cap.
#[tokio::test]
async fn a_signed_webhook_channel_is_not_capped_while_a_sibling_none_channel_still_is() {
    let (pool, _c) = test_pool().await;
    let iris = insert_user(&pool, "iris").await;
    grant_role(&pool, "user", &iris.0.to_string(), "invoke", "tool:*").await;

    insert_signed_webhook_channel(&pool, "slack-verified").await;
    grant_role(
        &pool,
        "channel_instance",
        "slack-verified",
        "invoke",
        "tool:*",
    )
    .await;
    insert_channel(&pool, "irc-unverified", "none").await;
    grant_role(
        &pool,
        "channel_instance",
        "irc-unverified",
        "invoke",
        "tool:*",
    )
    .await;

    let engine = SqlPolicyEngine::new(pool.clone());

    let signed_webhook_decision = engine
        .authorize(&AuthzRequest {
            principal: PrincipalId(iris.0),
            verb: Verb::Invoke,
            resource: ResourceRef("tool:b".to_string()),
            channel: Some(ChannelInstanceId("slack-verified".to_string())),
            via: None,
            rationale: None,
            agent_run: None,
        })
        .await
        .expect("authorize");
    assert_eq!(
        signed_webhook_decision,
        Decision::Allow,
        "a signed_webhook channel must not be capped by the unverified ceiling"
    );

    let none_decision = engine
        .authorize(&AuthzRequest {
            principal: PrincipalId(iris.0),
            verb: Verb::Invoke,
            resource: ResourceRef("tool:b".to_string()),
            channel: Some(ChannelInstanceId("irc-unverified".to_string())),
            via: None,
            rationale: None,
            agent_run: None,
        })
        .await
        .expect("authorize");
    match none_decision {
        Decision::Deny { .. } => {}
        Decision::Allow => panic!(
            "a sibling `none`-verification channel with the identical wide binding must still be capped"
        ),
    }
}

/// U3: unwidened (freshly migrated) unverified-ceiling denies EVERYTHING
/// on an unverified instance, even a grant the channel's own ceiling
/// allows.
#[tokio::test]
async fn an_unwidened_unverified_ceiling_denies_everything_on_an_unverified_instance() {
    let (pool, _c) = test_pool().await;
    let gina = insert_user(&pool, "gina").await;
    grant_role(&pool, "user", &gina.0.to_string(), "invoke", "tool:*").await;
    insert_channel(&pool, "irc-fresh", "none").await;
    grant_role(&pool, "channel_instance", "irc-fresh", "invoke", "tool:*").await;

    let engine = SqlPolicyEngine::new(pool.clone());
    let decision = engine
        .authorize(&AuthzRequest {
            principal: PrincipalId(gina.0),
            verb: Verb::Invoke,
            resource: ResourceRef("tool:anything".to_string()),
            channel: Some(ChannelInstanceId("irc-fresh".to_string())),
            via: None,
            rationale: None,
            agent_run: None,
        })
        .await
        .expect("authorize");
    match decision {
        Decision::Deny { .. } => {}
        Decision::Allow => {
            panic!("a freshly-migrated (empty) unverified-ceiling must deny everything")
        }
    }
}

/// The regression this whole design closes: a verification DOWNGRADE
/// (`oidc_jwt` -> `none`, the exact write path `PUT
/// /admin/registry/channels/:type` performs with no guard of its own)
/// caps the very next authorize() call, with zero code change to the
/// registry route itself -- proving U2's "one chokepoint, not four
/// write-path guards" claim.
#[tokio::test]
async fn a_verification_downgrade_caps_the_next_authorize_call() {
    let (pool, _c) = test_pool().await;
    let henry = insert_user(&pool, "henry").await;
    grant_role(&pool, "user", &henry.0.to_string(), "invoke", "tool:*").await;
    insert_channel(&pool, "chan-downgrade", "oidc_jwt").await;
    grant_role(
        &pool,
        "channel_instance",
        "chan-downgrade",
        "invoke",
        "tool:*",
    )
    .await;

    let engine = SqlPolicyEngine::new(pool.clone());
    let before = engine
        .authorize(&AuthzRequest {
            principal: PrincipalId(henry.0),
            verb: Verb::Invoke,
            resource: ResourceRef("tool:x".to_string()),
            channel: Some(ChannelInstanceId("chan-downgrade".to_string())),
            via: None,
            rationale: None,
            agent_run: None,
        })
        .await
        .expect("authorize");
    assert_eq!(
        before,
        Decision::Allow,
        "verified, must be unrestricted before the downgrade"
    );

    sqlx::query(
        "UPDATE channel_manifest SET verification = 'none' WHERE type = 'chan-downgrade-type'",
    )
    .execute(&pool)
    .await
    .unwrap();

    let after = engine
        .authorize(&AuthzRequest {
            principal: PrincipalId(henry.0),
            verb: Verb::Invoke,
            resource: ResourceRef("tool:x".to_string()),
            channel: Some(ChannelInstanceId("chan-downgrade".to_string())),
            via: None,
            rationale: None,
            agent_run: None,
        })
        .await
        .expect("authorize");
    match after {
        Decision::Deny { .. } => {}
        Decision::Allow => {
            panic!("a downgrade to verification=none must cap the very next authorize() call")
        }
    }
}

/// Spec-delta 1: a channel id with a role_binding but NO channel_manifest
/// row at all is treated as unverified (capped), not as "no
/// restriction."
#[tokio::test]
async fn a_channel_with_no_manifest_row_at_all_is_treated_as_unverified() {
    let (pool, _c) = test_pool().await;
    let ivy = insert_user(&pool, "ivy").await;
    grant_role(&pool, "user", &ivy.0.to_string(), "invoke", "tool:*").await;
    // Deliberately no insert_channel() call -- "ghost-channel" has a
    // role_binding but no channel_manifest/channel_instance row.
    grant_role(
        &pool,
        "channel_instance",
        "ghost-channel",
        "invoke",
        "tool:*",
    )
    .await;

    let engine = SqlPolicyEngine::new(pool.clone());
    let decision = engine
        .authorize(&AuthzRequest {
            principal: PrincipalId(ivy.0),
            verb: Verb::Invoke,
            resource: ResourceRef("tool:x".to_string()),
            channel: Some(ChannelInstanceId("ghost-channel".to_string())),
            via: None,
            rationale: None,
            agent_run: None,
        })
        .await
        .expect("authorize");
    match decision {
        Decision::Deny { .. } => {}
        Decision::Allow => {
            panic!("a channel with no manifest row must fail closed (unverified), not unrestricted")
        }
    }
}

/// Gate-4 regression (turn.rs `originated_turn_fires_with_the_pinned_
/// principal_not_an_injected_one`): the fire-time re-authorization of a
/// schedule's own resource (`schedule:<uuid>`) must succeed on an
/// UNVERIFIED channel even with `unverified-ceiling` seeded empty (the
/// out-of-the-box default, migration 0023) -- exactly the two-binding
/// shape `grant_schedule_invoke` (crates/store/src/schedule.rs) writes:
/// one exact-resource grant to the creating user, one to the creating
/// channel_instance's ceiling. Before the fix this denied unconditionally
/// (a schedule id is a UUID chosen at creation time, so it can never be
/// pre-named in `unverified-ceiling`, unlike every other D4 e2e widening).
#[tokio::test]
async fn a_schedules_own_fire_time_check_is_exempt_from_the_unverified_cap() {
    let (pool, _c) = test_pool().await;
    let frank = insert_user(&pool, "frank").await;
    insert_channel(&pool, "sched-unverified", "none").await;
    let schedule_resource = format!("schedule:{}", Uuid::new_v4());

    // Mirrors `grant_schedule_invoke` exactly: the SAME exact resource
    // granted to both the creating user and the creating channel's
    // ceiling. `unverified-ceiling` is left at its seeded-empty default --
    // deliberately not widened, since this is not a capability an
    // operator ever names.
    grant_role(
        &pool,
        "user",
        &frank.0.to_string(),
        "invoke",
        &schedule_resource,
    )
    .await;
    grant_role(
        &pool,
        "channel_instance",
        "sched-unverified",
        "invoke",
        &schedule_resource,
    )
    .await;

    let engine = SqlPolicyEngine::new(pool.clone());
    let decision = engine
        .authorize(&AuthzRequest {
            principal: PrincipalId(frank.0),
            verb: Verb::Invoke,
            resource: ResourceRef(schedule_resource),
            channel: Some(ChannelInstanceId("sched-unverified".to_string())),
            via: None,
            rationale: None,
            agent_run: None,
        })
        .await
        .expect("authorize");
    assert_eq!(
        decision,
        Decision::Allow,
        "a schedule's own exact self-grant must bypass the unverified cap even with \
         unverified-ceiling empty"
    );
}

/// Gate-4 review follow-up: the schedule exemption above must NOT open a
/// blanket "invoke any schedule" hole. An ordinary, admin-bound
/// `schedule:*` grant on an unverified channel's ceiling -- syntactically
/// valid (`rbac::valid_resource_string` accepts `kind:*` for every kind)
/// but never something `grant_schedule_invoke` itself writes -- must stay
/// fully capped by `unverified-ceiling`, exactly like `tool:*` or
/// `credential:*` would. Positive control: the SAME binding on a VERIFIED
/// channel is not capped (proves this is the unverified-cap path, not a
/// missing grant).
#[tokio::test]
async fn a_schedule_wildcard_grant_stays_capped_by_the_unverified_ceiling() {
    let (pool, _c) = test_pool().await;
    let grace = insert_user(&pool, "grace").await;
    let target_resource = format!("schedule:{}", Uuid::new_v4());

    grant_role(
        &pool,
        "user",
        &grace.0.to_string(),
        "invoke",
        &target_resource,
    )
    .await;

    insert_channel(&pool, "sched-wildcard-unverified", "none").await;
    grant_role(
        &pool,
        "channel_instance",
        "sched-wildcard-unverified",
        "invoke",
        "schedule:*",
    )
    .await;
    // unverified-ceiling stays at its seeded-empty default.

    let engine = SqlPolicyEngine::new(pool.clone());
    let denied = engine
        .authorize(&AuthzRequest {
            principal: PrincipalId(grace.0),
            verb: Verb::Invoke,
            resource: ResourceRef(target_resource.clone()),
            channel: Some(ChannelInstanceId("sched-wildcard-unverified".to_string())),
            via: None,
            rationale: None,
            agent_run: None,
        })
        .await
        .expect("authorize");
    match denied {
        Decision::Deny { reason } => assert!(
            reason.contains("unverified-ceiling"),
            "a schedule:* grant must stay capped, with the distinct U6 reason: {reason:?}"
        ),
        Decision::Allow => panic!(
            "a schedule:* grant on an unverified channel's ceiling must not let it invoke an \
             arbitrary schedule id -- only the exact self-grant shape is exempt"
        ),
    }

    // Positive control: the identical wildcard binding on a VERIFIED
    // channel is not capped at all.
    insert_channel(&pool, "sched-wildcard-verified", "oidc_jwt").await;
    grant_role(
        &pool,
        "channel_instance",
        "sched-wildcard-verified",
        "invoke",
        "schedule:*",
    )
    .await;
    let allowed = engine
        .authorize(&AuthzRequest {
            principal: PrincipalId(grace.0),
            verb: Verb::Invoke,
            resource: ResourceRef(target_resource),
            channel: Some(ChannelInstanceId("sched-wildcard-verified".to_string())),
            via: None,
            rationale: None,
            agent_run: None,
        })
        .await
        .expect("authorize");
    assert_eq!(allowed, Decision::Allow);
}

async fn authorize_invoke(
    engine: &SqlPolicyEngine,
    who: PrincipalId,
    resource: &str,
    chan: &str,
) -> Decision {
    engine
        .authorize(&AuthzRequest {
            principal: who,
            verb: Verb::Invoke,
            resource: ResourceRef(resource.to_string()),
            channel: Some(ChannelInstanceId(chan.to_string())),
            via: None,
            rationale: None,
            agent_run: None,
        })
        .await
        .expect("authorize")
}

/// T-A: the freshly migrated (EMPTY) attested-ceiling denies everything on an attested instance, even a grant the channel's own
/// ceiling allows. Positive control: the identical bindings on a VERIFIED instance allow.
#[tokio::test]
async fn an_unwidened_attested_ceiling_denies_everything_on_an_attested_instance() {
    let (pool, _c) = test_pool().await;
    let u = insert_user(&pool, "aria").await;
    grant_role(&pool, "user", &u.0.to_string(), "invoke", "tool:*").await;
    insert_channel(&pool, "dev-fresh", "adapter_attested").await;
    grant_role(&pool, "channel_instance", "dev-fresh", "invoke", "tool:*").await;
    insert_channel(&pool, "web-fresh", "oidc_jwt").await;
    grant_role(&pool, "channel_instance", "web-fresh", "invoke", "tool:*").await;
    let engine = SqlPolicyEngine::new(pool.clone());
    match authorize_invoke(&engine, u, "tool:anything", "dev-fresh").await {
        Decision::Deny { reason } => assert!(reason.contains("attested-ceiling"), "{reason}"),
        Decision::Allow => panic!("an empty attested-ceiling must deny everything"),
    }
    assert_eq!(
        authorize_invoke(&engine, u, "tool:anything", "web-fresh").await,
        Decision::Allow
    );
}

/// T-B: a widened attested-ceiling caps a wide instance binding with the DISTINCT reason (and writes it to the audit row).
#[tokio::test]
async fn attested_ceiling_caps_a_wide_channel_binding_with_the_distinct_deny_reason() {
    let (pool, _c) = test_pool().await;
    let u = insert_user(&pool, "bram").await;
    grant_role(&pool, "user", &u.0.to_string(), "invoke", "tool:*").await;
    insert_channel(&pool, "dev-wide", "adapter_attested").await;
    grant_role(&pool, "channel_instance", "dev-wide", "invoke", "tool:*").await;
    widen_attested_ceiling(&pool, "tool:a").await;
    let engine = SqlPolicyEngine::new(pool.clone());
    assert_eq!(
        authorize_invoke(&engine, u, "tool:a", "dev-wide").await,
        Decision::Allow
    );
    match authorize_invoke(&engine, u, "tool:b", "dev-wide").await {
        Decision::Deny { reason } => {
            assert_eq!(
                reason,
                "channel is adapter-attested; attested-ceiling does not permit Invoke on tool:b"
            );
        }
        Decision::Allow => panic!("tool:b must be capped by attested-ceiling"),
    }
    let audited: String = sqlx::query_scalar(
        "SELECT reason FROM authz_audit WHERE principal = $1 AND verdict = 'deny' ORDER BY id DESC LIMIT 1",
    ).bind(u.0).fetch_one(&pool).await.unwrap();
    assert!(audited.contains("attested-ceiling"), "{audited}");
}

/// T-C: the two caps are independent. Widening unverified-ceiling does not lift an attested channel; widening attested-ceiling
/// does not lift a `none` channel. Each negative has its positive control in the same test.
#[tokio::test]
async fn the_two_trust_caps_are_independent() {
    let (pool, _c) = test_pool().await;
    let u = insert_user(&pool, "cara").await;
    grant_role(&pool, "user", &u.0.to_string(), "invoke", "tool:*").await;
    for (id, scheme) in [("dev-ind", "adapter_attested"), ("irc-ind", "none")] {
        insert_channel(&pool, id, scheme).await;
        grant_role(&pool, "channel_instance", id, "invoke", "tool:*").await;
    }
    let engine = SqlPolicyEngine::new(pool.clone());
    widen_unverified_ceiling(&pool, "tool:only-unverified").await;
    assert!(
        matches!(
            authorize_invoke(&engine, u, "tool:only-unverified", "dev-ind").await,
            Decision::Deny { .. }
        ),
        "widening unverified-ceiling must NOT lift an attested channel"
    );
    assert_eq!(
        authorize_invoke(&engine, u, "tool:only-unverified", "irc-ind").await,
        Decision::Allow,
        "control: it does lift the none channel"
    );
    widen_attested_ceiling(&pool, "tool:only-attested").await;
    assert!(
        matches!(
            authorize_invoke(&engine, u, "tool:only-attested", "irc-ind").await,
            Decision::Deny { .. }
        ),
        "widening attested-ceiling must NOT lift a none channel"
    );
    assert_eq!(
        authorize_invoke(&engine, u, "tool:only-attested", "dev-ind").await,
        Decision::Allow,
        "control: it does lift the attested channel"
    );
}

/// U9 on attested: a literal `schedule:<uuid>` with an exact raw-ceiling grant is exempt from the attested cap; a `schedule:*`
/// wildcard stays capped with the attested reason.
#[tokio::test]
async fn the_schedule_self_exemption_applies_identically_to_the_attested_cap() {
    let (pool, _c) = test_pool().await;
    let u = insert_user(&pool, "dina").await;
    insert_channel(&pool, "dev-sched", "adapter_attested").await;
    let own = format!("schedule:{}", Uuid::new_v4());
    grant_role(&pool, "user", &u.0.to_string(), "invoke", &own).await;
    grant_role(&pool, "channel_instance", "dev-sched", "invoke", &own).await;
    let engine = SqlPolicyEngine::new(pool.clone());
    assert_eq!(
        authorize_invoke(&engine, u, &own, "dev-sched").await,
        Decision::Allow,
        "exact self-grant is exempt with attested-ceiling empty"
    );

    let other = format!("schedule:{}", Uuid::new_v4());
    grant_role(&pool, "user", &u.0.to_string(), "invoke", &other).await;
    insert_channel(&pool, "dev-sched-wild", "adapter_attested").await;
    grant_role(
        &pool,
        "channel_instance",
        "dev-sched-wild",
        "invoke",
        "schedule:*",
    )
    .await;
    match authorize_invoke(&engine, u, &other, "dev-sched-wild").await {
        Decision::Deny { reason } => assert!(reason.contains("attested-ceiling"), "{reason}"),
        Decision::Allow => panic!("a schedule:* grant must stay capped by attested-ceiling"),
    }
    insert_channel(&pool, "web-sched-wild", "oidc_jwt").await;
    grant_role(
        &pool,
        "channel_instance",
        "web-sched-wild",
        "invoke",
        "schedule:*",
    )
    .await;
    assert_eq!(
        authorize_invoke(&engine, u, &other, "web-sched-wild").await,
        Decision::Allow,
        "control: verified channel, same binding"
    );
}

/// An unknown scheme string in the column (possible only if the CHECK were bypassed) is Unverified, never Attested: it is capped by
/// UNVERIFIED-ceiling, not by attested-ceiling.
#[tokio::test]
async fn a_corrupt_verification_value_is_capped_by_unverified_ceiling_not_attested() {
    let (pool, _c) = test_pool().await;
    let u = insert_user(&pool, "ezra").await;
    grant_role(&pool, "user", &u.0.to_string(), "invoke", "tool:*").await;
    insert_channel(&pool, "dev-corrupt", "adapter_attested").await;
    grant_role(&pool, "channel_instance", "dev-corrupt", "invoke", "tool:*").await;
    sqlx::query("ALTER TABLE channel_manifest DROP CONSTRAINT channel_manifest_verification_check")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE channel_manifest SET verification = 'ADAPTER_ATTESTED' WHERE type = 'dev-corrupt-type'").execute(&pool).await.unwrap();
    widen_attested_ceiling(&pool, "tool:x").await; // would allow if it were read as Attested
    let engine = SqlPolicyEngine::new(pool.clone());
    match authorize_invoke(&engine, u, "tool:x", "dev-corrupt").await {
        Decision::Deny { reason } => assert!(reason.contains("unverified-ceiling"), "{reason}"),
        Decision::Allow => panic!("an unknown scheme must never be read as Attested (or Verified)"),
    }
}

/// Forgejo #5: an instance's `ceiling_role` override replaces the
/// install-wide `unverified-ceiling` for that instance only; an instance
/// without one still falls back to it; the override never applies to a
/// verified channel.
#[tokio::test]
async fn a_per_instance_ceiling_role_overrides_the_install_wide_cap_for_that_instance_only() {
    let (pool, _c) = test_pool().await;
    let gina = insert_user(&pool, "gina").await;
    grant_role(&pool, "user", &gina.0.to_string(), "invoke", "tool:*").await;
    for ch in ["irc-override", "irc-default", "web-verified-ovr"] {
        insert_channel(
            &pool,
            ch,
            if ch.starts_with("web") {
                "oidc_jwt"
            } else {
                "none"
            },
        )
        .await;
        grant_role(&pool, "channel_instance", ch, "invoke", "tool:*").await;
    }
    // Install-wide cap allows only tool:a; the custom role allows only tool:b.
    widen_unverified_ceiling(&pool, "tool:a").await;
    sqlx::query("INSERT INTO role (id, name) VALUES (gen_random_uuid(), 'custom-cap')")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO role_permission (role_id, verb, resource) \
         SELECT id, 'invoke', 'tool:b' FROM role WHERE name = 'custom-cap'",
    )
    .execute(&pool)
    .await
    .unwrap();
    for ch in ["irc-override", "web-verified-ovr"] {
        sqlx::query("UPDATE channel_instance SET ceiling_role = 'custom-cap' WHERE id = $1")
            .bind(ch)
            .execute(&pool)
            .await
            .unwrap();
    }

    let engine = SqlPolicyEngine::new(pool.clone());
    let check = |ch: &'static str, res: &'static str| {
        let engine = &engine;
        let p = PrincipalId(gina.0);
        async move {
            engine
                .authorize(&AuthzRequest {
                    principal: p,
                    verb: Verb::Invoke,
                    resource: ResourceRef(res.to_string()),
                    channel: Some(ChannelInstanceId(ch.to_string())),
                    via: None,
                    rationale: None,
                    agent_run: None,
                })
                .await
                .expect("authorize")
        }
    };
    assert_eq!(check("irc-override", "tool:b").await, Decision::Allow);
    match check("irc-override", "tool:a").await {
        Decision::Deny { reason } => assert!(reason.contains("custom-cap"), "{reason}"),
        Decision::Allow => panic!("the override replaces the install-wide cap"),
    }
    // No override: install-wide role.
    assert_eq!(check("irc-default", "tool:a").await, Decision::Allow);
    assert!(matches!(
        check("irc-default", "tool:b").await,
        Decision::Deny { .. }
    ));
    // Verified channel: never capped, override ignored.
    assert_eq!(check("web-verified-ovr", "tool:a").await, Decision::Allow);
}
