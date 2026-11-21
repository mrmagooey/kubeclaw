//! `mint_workload_identity` against real Postgres (spec §9.2): provenance, filters, disabled,
//! service principal, unverified channel, lookup failure, budget, freshness bound.
use kubeclaw_broker::{GroupClaim, IdentityClaims, KeyRing};
use kubeclaw_coordinator::principal_claims::{
    mint_workload_identity, ClaimsContext, ClaimsMintError, MintedIdentity,
    WorkloadIdentityRequest, DEFAULT_IDENTITY_TOKEN_MAX_BYTES,
};
use kubeclaw_store::registry::IdentityClaimsDecl;
use kubeclaw_store::PrincipalId;
use sqlx::PgPool;
use std::time::Duration;
use uuid::Uuid;

use kubeclaw_test_support::fixtures::{add_member, insert_channel, insert_user};

const IDP: &str = "https://idp.example:8443";

fn decl(v: serde_json::Value) -> IdentityClaimsDecl {
    serde_json::from_value(v).unwrap()
}

async fn mint(
    pool: &PgPool,
    ring: &KeyRing,
    principal: Uuid,
    channel: &str,
    d: Option<&IdentityClaimsDecl>,
    max_bytes: usize,
) -> Result<MintedIdentity, ClaimsMintError> {
    mint_workload_identity(WorkloadIdentityRequest {
        pool,
        keyring: ring,
        principal: PrincipalId(principal),
        context: if channel.is_empty() {
            ClaimsContext::Service
        } else {
            ClaimsContext::Channel(channel)
        },
        conversation_ref: "conv-1",
        audience: "echo",
        decl: d,
        ttl: Duration::from_secs(60),
        max_bytes,
        workload: "capability:echo",
        purpose: None,
    })
    .await
}

fn verify(ring: &KeyRing, m: &MintedIdentity) -> IdentityClaims {
    ring.verifying_only()
        .verify_identity(&m.token, "echo")
        .expect("verifies for aud=echo")
}

fn g(name: &str, source: &str) -> GroupClaim {
    GroupClaim::new(name, source)
}

/// A group name and its provenance: the data model allows ONE membership per (group, user)
/// (`group.name` is UNIQUE, `group_member` PK is (group_id, user_id)), so a same-named IdP and
/// local group cannot coexist for one user. Pinned instead: distinct sources for distinct
/// groups, the same group name carrying a different source for different users, and
/// first-writer-wins provenance when an IdP claim names a locally held group.
#[tokio::test]
async fn provenance_is_carried_per_membership_and_first_writer_keeps_it() {
    let (pool, _c) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "chan", "oidc_jwt").await;
    let ring = KeyRing::generate("k1");
    let all = decl(serde_json::json!({"groups": true}));
    let alice = insert_user(&pool, "alice", None, "active").await;
    let bob = insert_user(&pool, "bob", None, "active").await;
    add_member(&pool, alice, "authors", &format!("oidc:{IDP}")).await;
    add_member(&pool, alice, "ops", "local").await;
    add_member(&pool, bob, "authors", "local").await;
    let a = verify(
        &ring,
        &mint(&pool, &ring, alice, "chan", Some(&all), 4096)
            .await
            .unwrap(),
    );
    assert_eq!(
        a.groups,
        Some(vec![
            g("authors", &format!("oidc:{IDP}")),
            g("ops", "local")
        ])
    );
    let b = verify(
        &ring,
        &mint(&pool, &ring, bob, "chan", Some(&all), 4096)
            .await
            .unwrap(),
    );
    assert_eq!(
        b.groups,
        Some(vec![g("authors", "local")]),
        "same group name, bob's own provenance"
    );
    // an IdP claim naming a group alice already holds locally leaves its provenance local
    kubeclaw_store::identity::reconcile_groups(
        &pool,
        PrincipalId(alice),
        IDP,
        &["ops".to_string()],
    )
    .await
    .unwrap();
    let a2 = verify(
        &ring,
        &mint(&pool, &ring, alice, "chan", Some(&all), 4096)
            .await
            .unwrap(),
    );
    assert!(
        a2.groups.unwrap().contains(&g("ops", "local")),
        "first writer wins"
    );
}

#[tokio::test]
async fn prefix_and_source_filters_apply_to_database_memberships() {
    let (pool, _c) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "chan", "oidc_jwt").await;
    let ring = KeyRing::generate("k1");
    let u = insert_user(&pool, "alice", Some("a@example.com"), "active").await;
    add_member(&pool, u, "team-a", &format!("oidc:{IDP}")).await;
    add_member(&pool, u, "team-b", "local").await;
    add_member(&pool, u, "ops", &format!("oidc:{IDP}")).await;
    let by_prefix = decl(serde_json::json!({"groups": {"prefixes": ["team-"]}}));
    let c = verify(
        &ring,
        &mint(&pool, &ring, u, "chan", Some(&by_prefix), 4096)
            .await
            .unwrap(),
    );
    assert_eq!(
        c.groups,
        Some(vec![
            g("team-a", &format!("oidc:{IDP}")),
            g("team-b", "local")
        ])
    );
    let by_source = decl(serde_json::json!({"groups": {"sources": ["oidc:*"]}}));
    let c = verify(
        &ring,
        &mint(&pool, &ring, u, "chan", Some(&by_source), 4096)
            .await
            .unwrap(),
    );
    assert_eq!(
        c.groups,
        Some(vec![
            g("ops", &format!("oidc:{IDP}")),
            g("team-a", &format!("oidc:{IDP}"))
        ])
    );
    let both = decl(serde_json::json!({"groups": {"prefixes": ["team-"], "sources": ["local"]}}));
    let c = verify(
        &ring,
        &mint(&pool, &ring, u, "chan", Some(&both), 4096)
            .await
            .unwrap(),
    );
    assert_eq!(c.groups, Some(vec![g("team-b", "local")]));
}

#[tokio::test]
async fn a_disabled_or_unknown_principal_gets_no_token_and_an_active_one_does() {
    let (pool, _c) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "chan", "oidc_jwt").await;
    let ring = KeyRing::generate("k1");
    let d = decl(serde_json::json!({"username": true}));
    let off = insert_user(&pool, "off", None, "disabled").await;
    let on = insert_user(&pool, "on", None, "active").await;
    assert!(matches!(
        mint(&pool, &ring, off, "chan", Some(&d), 4096).await,
        Err(ClaimsMintError::PrincipalUnavailable)
    ));
    assert!(matches!(
        mint(&pool, &ring, Uuid::new_v4(), "chan", Some(&d), 4096).await,
        Err(ClaimsMintError::PrincipalUnavailable)
    ));
    assert!(
        mint(&pool, &ring, on, "chan", Some(&d), 4096).await.is_ok(),
        "positive control"
    );
    // re-enabling takes effect on the very next mint (no cache)
    sqlx::query(r#"UPDATE "user" SET status = 'active' WHERE id = $1"#)
        .bind(off)
        .execute(&pool)
        .await
        .unwrap();
    assert!(mint(&pool, &ring, off, "chan", Some(&d), 4096)
        .await
        .is_ok());
}

#[tokio::test]
async fn a_service_context_mint_carries_no_channel_trust() {
    let (pool, _c) = kubeclaw_test_support::fresh_db().await;
    let ring = KeyRing::generate("k1");
    let sp = kubeclaw_store::identity::create_service_principal(&pool, "echo")
        .await
        .unwrap();
    let c = verify(
        &ring,
        &mint(&pool, &ring, sp.id, "", None, 4096).await.unwrap(),
    );
    assert_eq!((c.channel_verified, c.channel_trust), (None, None));
    // positive control: a channel-context mint for the same principal carries both
    let u = insert_user(&pool, "alice", None, "active").await;
    insert_channel(&pool, "c-ctl", "oidc_jwt").await;
    let c = verify(
        &ring,
        &mint(&pool, &ring, u, "c-ctl", None, 4096).await.unwrap(),
    );
    assert_eq!(
        (c.channel_verified, c.channel_trust.as_deref()),
        (Some(true), Some("verified"))
    );
}

#[tokio::test]
async fn a_service_principal_gets_the_exact_fixture_and_no_channel_verified() {
    let (pool, _c) = kubeclaw_test_support::fresh_db().await;
    let ring = KeyRing::generate("k1");
    let sp = kubeclaw_store::identity::create_service_principal(&pool, "echo")
        .await
        .unwrap();
    let all = decl(serde_json::json!({"username": true, "email": true, "groups": true}));
    let c = verify(
        &ring,
        &mint(&pool, &ring, sp.id, "", Some(&all), 4096)
            .await
            .unwrap(),
    );
    assert_eq!(c.channel_verified, None, "service mode has no channel");
    assert_eq!(c.channel_trust, None, "service mode has no channel trust");
    assert_eq!(c.username.as_deref(), Some("svc:echo"));
    assert_eq!(c.email, Some(None), "declared, no email on record");
    assert_eq!(c.groups, Some(vec![]), "declared, none");
    assert_eq!(
        (c.channel_instance.as_str(), c.conversation_ref.as_str()),
        ("", "conv-1")
    );
}

/// D4 (mutation 1), against real rows.
#[tokio::test]
async fn an_unverified_channel_discloses_only_the_flag_and_a_verified_one_discloses_the_declaration(
) {
    let (pool, _c) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "unverified", "none").await;
    insert_channel(&pool, "verified", "oidc_jwt").await;
    insert_channel(&pool, "matrix", "matrix_event").await;
    insert_channel(&pool, "webhook", "signed_webhook").await;
    let ring = KeyRing::generate("k1");
    let u = insert_user(&pool, "alice", Some("a@example.com"), "active").await;
    add_member(&pool, u, "authors", "local").await;
    let all = decl(serde_json::json!({"username": true, "email": true, "groups": true}));
    let c = verify(
        &ring,
        &mint(&pool, &ring, u, "unverified", Some(&all), 4096)
            .await
            .unwrap(),
    );
    assert_eq!(
        (c.channel_verified, c.username, c.email, c.groups),
        (Some(false), None, None, None)
    );
    for chan in ["verified", "matrix", "webhook"] {
        let c = verify(
            &ring,
            &mint(&pool, &ring, u, chan, Some(&all), 4096).await.unwrap(),
        );
        assert_eq!(c.channel_verified, Some(true), "{chan}");
        assert_eq!(c.username.as_deref(), Some("alice"), "{chan}");
        assert_eq!(c.email, Some(Some("a@example.com".to_string())), "{chan}");
        assert_eq!(c.groups, Some(vec![g("authors", "local")]), "{chan}");
    }
}

/// Fail closed (mutation 2's home): a channel that does not exist never reads as verified.
#[tokio::test]
async fn a_channel_lookup_failure_fails_the_mint_closed() {
    let (pool, _c) = kubeclaw_test_support::fresh_db().await;
    let ring = KeyRing::generate("k1");
    let u = insert_user(&pool, "alice", None, "active").await;
    let d = decl(serde_json::json!({"username": true}));
    let err = mint(&pool, &ring, u, "no-such-channel", Some(&d), 4096)
        .await
        .unwrap_err();
    assert!(matches!(err, ClaimsMintError::Internal(_)), "{err}");
    // also for an UNDECLARED workload: channel_verified is always attached, so the lookup always runs
    assert!(matches!(
        mint(&pool, &ring, u, "no-such-channel", None, 4096).await,
        Err(ClaimsMintError::Internal(_))
    ));
    insert_channel(&pool, "no-such-channel", "oidc_jwt").await;
    assert!(
        mint(&pool, &ring, u, "no-such-channel", Some(&d), 4096)
            .await
            .is_ok(),
        "positive control: once it exists"
    );
}

#[tokio::test]
async fn an_undeclared_workload_gets_only_channel_verified_and_reads_no_attributes() {
    let (pool, _c) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "chan", "oidc_jwt").await;
    let ring = KeyRing::generate("k1");
    // A DISABLED user with no declaration still mints (nothing about the user is disclosed, so
    // nothing is read): the attribute load, and therefore the disabled check, run only for
    // workloads that declared claims. Control: the same user WITH a declaration is refused.
    let off = insert_user(&pool, "off", None, "disabled").await;
    let m = mint(&pool, &ring, off, "chan", None, 4096)
        .await
        .expect("no declaration, no attribute read");
    assert_eq!(m.claim_names, vec!["channel_verified", "channel_trust"]);
    let empty = decl(serde_json::json!({"username": false, "groups": false}));
    assert!(
        mint(&pool, &ring, off, "chan", Some(&empty), 4096)
            .await
            .is_ok(),
        "an all-false declaration is nothing declared"
    );
    let d = decl(serde_json::json!({"username": true}));
    assert!(matches!(
        mint(&pool, &ring, off, "chan", Some(&d), 4096).await,
        Err(ClaimsMintError::PrincipalUnavailable)
    ));
    // service mode + undeclared: no claims at all
    let sp = kubeclaw_store::identity::create_service_principal(&pool, "echo")
        .await
        .unwrap();
    let m = mint(&pool, &ring, sp.id, "", None, 4096).await.unwrap();
    assert!(m.claim_names.is_empty());
}

/// Mutation 3 (truncate instead of failing) must make this fail.
#[tokio::test]
async fn an_over_budget_user_fails_while_another_user_succeeds_on_the_same_declaration() {
    let (pool, _c) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "chan", "oidc_jwt").await;
    let ring = KeyRing::generate("k1");
    let big = insert_user(&pool, "big", None, "active").await;
    for i in 0..60 {
        add_member(
            &pool,
            big,
            &format!("department-{i:03}-engineering"),
            "local",
        )
        .await;
    }
    let small = insert_user(&pool, "small", None, "active").await;
    add_member(&pool, small, "department-000-engineering", "local").await;
    let all = decl(serde_json::json!({"username": true, "groups": true}));
    let err = mint(
        &pool,
        &ring,
        big,
        "chan",
        Some(&all),
        DEFAULT_IDENTITY_TOKEN_MAX_BYTES,
    )
    .await
    .unwrap_err();
    match &err {
        ClaimsMintError::TooLarge(t) => assert!(
            t.size > t.max && t.max == DEFAULT_IDENTITY_TOKEN_MAX_BYTES,
            "{t}"
        ),
        other => panic!("expected TooLarge: {other}"),
    }
    assert_eq!(err.code(), "identity_claims_too_large");
    assert!(
        mint(
            &pool,
            &ring,
            small,
            "chan",
            Some(&all),
            DEFAULT_IDENTITY_TOKEN_MAX_BYTES
        )
        .await
        .is_ok(),
        "the other user succeeds"
    );
    // positive control: the same big user with a raised budget gets ALL 60 groups, untruncated
    let m = mint(&pool, &ring, big, "chan", Some(&all), 1 << 20)
        .await
        .unwrap();
    assert_eq!(verify(&ring, &m).groups.unwrap().len(), 60);
}

/// The boundary measured through the helper, byte-counting, and the degenerate tiny budget.
#[tokio::test]
async fn multibyte_group_names_count_bytes_and_a_tiny_budget_refuses_everything() {
    let (pool, _c) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "chan", "oidc_jwt").await;
    let ring = KeyRing::generate("k1");
    let ascii = insert_user(&pool, "ascii", None, "active").await;
    let multi = insert_user(&pool, "multi", None, "active").await;
    for i in 0..20 {
        add_member(&pool, ascii, &format!("abc{i:02}"), "local").await;
        add_member(&pool, multi, &format!("日本語{i:02}"), "local").await;
    }
    let all = decl(serde_json::json!({"groups": true}));
    let l_ascii = mint(&pool, &ring, ascii, "chan", Some(&all), usize::MAX)
        .await
        .unwrap()
        .token
        .len();
    let l_multi = mint(&pool, &ring, multi, "chan", Some(&all), usize::MAX)
        .await
        .unwrap()
        .token
        .len();
    assert!(
        l_multi > l_ascii,
        "same char counts, more bytes: {l_multi} vs {l_ascii}"
    );
    assert!(
        mint(&pool, &ring, ascii, "chan", Some(&all), l_ascii)
            .await
            .is_ok(),
        "exactly at the limit passes"
    );
    assert!(
        matches!(
            mint(&pool, &ring, ascii, "chan", Some(&all), l_ascii - 1).await,
            Err(ClaimsMintError::TooLarge(_))
        ),
        "one byte over fails"
    );
    assert!(
        matches!(
            mint(&pool, &ring, multi, "chan", Some(&all), l_ascii).await,
            Err(ClaimsMintError::TooLarge(_))
        ),
        "bytes, not chars"
    );
    // a budget below even the claim-free token: every mint is refused cleanly, none panics
    assert!(matches!(
        mint(&pool, &ring, ascii, "chan", None, 10).await,
        Err(ClaimsMintError::TooLarge(_))
    ));
    assert!(matches!(
        mint(&pool, &ring, ascii, "", None, 10).await,
        Err(ClaimsMintError::TooLarge(_))
    ));
}

/// §5's documented bound, pinned: a group removed at the IdP but not yet reconciled still appears.
#[tokio::test]
async fn an_idp_group_removed_without_reconciliation_still_appears_until_reconciled() {
    let (pool, _c) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "chan", "oidc_jwt").await;
    let ring = KeyRing::generate("k1");
    let u = insert_user(&pool, "alice", None, "active").await;
    let all = decl(serde_json::json!({"groups": true}));
    kubeclaw_store::identity::reconcile_groups(
        &pool,
        PrincipalId(u),
        IDP,
        &["authors".to_string(), "ops".to_string()],
    )
    .await
    .unwrap();
    let before = verify(
        &ring,
        &mint(&pool, &ring, u, "chan", Some(&all), 4096)
            .await
            .unwrap(),
    );
    assert_eq!(before.groups.unwrap().len(), 2);
    // "the IdP removed `ops`" is invisible to KubeClaw: nothing ran. The membership stays.
    let still = verify(
        &ring,
        &mint(&pool, &ring, u, "chan", Some(&all), 4096)
            .await
            .unwrap(),
    );
    assert!(
        still
            .groups
            .unwrap()
            .contains(&g("ops", &format!("oidc:{IDP}"))),
        "documented bound (§5)"
    );
    // positive control: the next reconciliation (a login) makes the removal visible immediately
    kubeclaw_store::identity::reconcile_groups(
        &pool,
        PrincipalId(u),
        IDP,
        &["authors".to_string()],
    )
    .await
    .unwrap();
    let after = verify(
        &ring,
        &mint(&pool, &ring, u, "chan", Some(&all), 4096)
            .await
            .unwrap(),
    );
    assert_eq!(
        after.groups,
        Some(vec![g("authors", &format!("oidc:{IDP}"))])
    );
    // a LOCAL change is effective on the next mint (no cache)
    add_member(&pool, u, "ops", "local").await;
    let local = verify(
        &ring,
        &mint(&pool, &ring, u, "chan", Some(&all), 4096)
            .await
            .unwrap(),
    );
    assert!(local.groups.unwrap().contains(&g("ops", "local")));
}

/// Spec §3.4: the plan measures a typical token and records it next to the default (Task 8
/// copies the printed number into the author guide).
#[tokio::test]
async fn a_typical_token_with_ten_groups_is_far_below_the_default_budget() {
    let (pool, _c) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "chan", "oidc_jwt").await;
    let ring = KeyRing::generate("k1");
    let u = insert_user(
        &pool,
        "alice.example",
        Some("alice.example@corp.example.com"),
        "active",
    )
    .await;
    for i in 0..10 {
        add_member(
            &pool,
            u,
            &format!("engineering-team-{i}"),
            &format!("oidc:{IDP}"),
        )
        .await;
    }
    let all = decl(serde_json::json!({"username": true, "email": true, "groups": true}));
    let m = mint(
        &pool,
        &ring,
        u,
        "chan",
        Some(&all),
        DEFAULT_IDENTITY_TOKEN_MAX_BYTES,
    )
    .await
    .unwrap();
    eprintln!(
        "typical token (10 groups, username+email+groups): {} bytes",
        m.token.len()
    );
    assert!(
        m.token.len() < DEFAULT_IDENTITY_TOKEN_MAX_BYTES / 2,
        "{} bytes",
        m.token.len()
    );
    assert_eq!(
        m.claim_names,
        vec![
            "channel_verified",
            "channel_trust",
            "username",
            "email",
            "groups"
        ]
    );
}

/// Drift guard between two consumers of the channel's verification method: the mint's
/// `channel_verified` and `SqlPolicyEngine::authorize` (the unverified-ceiling cap). For each
/// method, the principal and the channel ceiling both grant a resource that `unverified-ceiling`
/// does not; `authorize` (its own query, no copied SQL) must deny exactly on `none`, and the
/// mint's `channel_verified` must equal that allow/deny result. A new method treated differently
/// by either side fails here.
#[tokio::test]
async fn channel_verified_agrees_with_authorize_for_every_verification_method() {
    use kubeclaw_policy::{
        AuthzRequest, Decision, PolicyEngine, ResourceRef, SqlPolicyEngine, Verb,
    };
    use kubeclaw_store::ChannelInstanceId;
    use kubeclaw_test_support::fixtures::grant_role;
    let (pool, _c) = kubeclaw_test_support::fresh_db().await;
    let ring = KeyRing::generate("k1");
    let engine = SqlPolicyEngine::new(pool.clone());
    let u = insert_user(&pool, "alice", None, "active").await;
    let resource = "tool:drift-guard";
    grant_role(&pool, "user", &u.to_string(), resource).await;
    for method in [
        "none",
        "oidc_jwt",
        "matrix_event",
        "signed_webhook",
        "adapter_attested",
    ] {
        let id = format!("c-{method}");
        insert_channel(&pool, &id, method).await;
        grant_role(&pool, "channel_instance", &id, resource).await;
        let decision = engine
            .authorize(&AuthzRequest {
                principal: PrincipalId(u),
                verb: Verb::Invoke,
                resource: ResourceRef(resource.to_string()),
                channel: Some(ChannelInstanceId(id.clone())),
                via: None,
                rationale: None,
                agent_run: None,
            })
            .await
            .unwrap();
        let allowed = decision == Decision::Allow;
        let capped = matches!(method, "none" | "adapter_attested");
        assert_eq!(
            allowed, !capped,
            "{method}: authorize decision {decision:?}"
        );
        let m = mint(&pool, &ring, u, &id, None, 4096).await.unwrap();
        let claims = verify(&ring, &m);
        assert_eq!(claims.channel_verified, Some(allowed), "{method}");
        let want_trust = match method {
            "none" => "unverified",
            "adapter_attested" => "attested",
            _ => "verified",
        };
        assert_eq!(
            claims.channel_trust.as_deref(),
            Some(want_trust),
            "{method}"
        );
    }
}

/// Fail closed: an empty channel is a bug, never service mode (which skips D4 suppression).
#[tokio::test]
async fn an_empty_channel_context_is_refused_not_treated_as_service_mode() {
    let (pool, _c) = kubeclaw_test_support::fresh_db().await;
    let ring = KeyRing::generate("k1");
    let u = insert_user(&pool, "alice", Some("a@example.com"), "active").await;
    let all = decl(serde_json::json!({"username": true, "email": true}));
    for d in [Some(&all), None] {
        let r = mint_workload_identity(WorkloadIdentityRequest {
            pool: &pool,
            keyring: &ring,
            principal: PrincipalId(u),
            context: ClaimsContext::Channel(""),
            conversation_ref: "conv-1",
            audience: "echo",
            decl: d,
            ttl: Duration::from_secs(60),
            max_bytes: 4096,
            workload: "capability:echo",
            purpose: None,
        })
        .await;
        match r {
            Err(ClaimsMintError::Internal(e)) => {
                assert!(!format!("{e:#}").contains("a@example.com"))
            }
            other => panic!("expected Internal, got {other:?}"),
        }
    }
    // positive control: genuine service mode for the same user is allowed
    assert!(mint(&pool, &ring, u, "", Some(&all), 4096).await.is_ok());
}

async fn mint_task_event(
    pool: &PgPool,
    ring: &KeyRing,
    principal: Uuid,
    channel: &str,
    d: Option<&IdentityClaimsDecl>,
    max_bytes: usize,
) -> Result<MintedIdentity, ClaimsMintError> {
    mint_workload_identity(WorkloadIdentityRequest {
        pool,
        keyring: ring,
        principal: PrincipalId(principal),
        context: ClaimsContext::Channel(channel),
        conversation_ref: "",
        audience: "echo",
        decl: d,
        ttl: Duration::from_secs(60),
        max_bytes,
        workload: "task_event:echo",
        purpose: Some(kubeclaw_broker::TASK_EVENT_PURPOSE),
    })
    .await
}

#[tokio::test]
async fn a_task_event_mint_has_the_purpose_an_empty_conversation_ref_and_the_declared_claims_on_a_verified_channel() {
    let (pool, _c) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "chan", "oidc_jwt").await;
    let ring = KeyRing::generate("k1");
    let u = insert_user(&pool, "alice", Some("a@example.com"), "active").await;
    let email = decl(serde_json::json!({"email": true}));
    let c = verify(
        &ring,
        &mint_task_event(&pool, &ring, u, "chan", Some(&email), 4096)
            .await
            .unwrap(),
    );
    assert_eq!(c.purpose.as_deref(), Some("task_event"));
    assert_eq!(
        (
            c.principal.as_str(),
            c.conversation_ref.as_str(),
            c.channel_instance.as_str()
        ),
        (u.to_string().as_str(), "", "chan")
    );
    assert_eq!(
        (c.channel_verified, c.email.clone()),
        (Some(true), Some(Some("a@example.com".to_string())))
    );
    assert!(
        c.username.is_none() && c.groups.is_none(),
        "only what was declared"
    );
    // an ordinary (purposeless) mint of the same inputs carries no purpose: control
    let plain = verify(
        &ring,
        &mint(&pool, &ring, u, "chan", Some(&email), 4096)
            .await
            .unwrap(),
    );
    assert_eq!(plain.purpose, None);
}

#[tokio::test]
async fn a_task_event_mint_on_an_unverified_channel_withholds_email_and_says_so() {
    let (pool, _c) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "chan-u", "none").await;
    let ring = KeyRing::generate("k1");
    let u = insert_user(&pool, "alice", Some("a@example.com"), "active").await;
    let all = decl(serde_json::json!({"username": true, "email": true, "groups": true}));
    let c = verify(
        &ring,
        &mint_task_event(&pool, &ring, u, "chan-u", Some(&all), 4096)
            .await
            .unwrap(),
    );
    assert_eq!(
        c.channel_verified,
        Some(false),
        "positive control: the probe sees the trust claim"
    );
    assert!(
        c.email.is_none() && c.username.is_none() && c.groups.is_none(),
        "D4: nothing about the user on an unverified channel"
    );
    assert_eq!(c.purpose.as_deref(), Some("task_event"));
}

#[tokio::test]
async fn a_task_event_mint_for_an_inactive_principal_is_unavailable_only_when_claims_are_declared() {
    let (pool, _c) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "chan", "oidc_jwt").await;
    let ring = KeyRing::generate("k1");
    let u = insert_user(&pool, "bob", Some("b@example.com"), "disabled").await;
    let email = decl(serde_json::json!({"email": true}));
    assert!(matches!(
        mint_task_event(&pool, &ring, u, "chan", Some(&email), 4096).await,
        Err(ClaimsMintError::PrincipalUnavailable)
    ));
    // The mint alone does NOT catch a disabled user for a capability declaring nothing: the worker's own principal gate (T10) must.
    assert!(mint_task_event(&pool, &ring, u, "chan", None, 4096)
        .await
        .is_ok());
}

#[tokio::test]
async fn a_task_event_mint_over_the_byte_budget_is_too_large_and_an_empty_channel_is_still_refused() {
    let (pool, _c) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "chan", "oidc_jwt").await;
    let ring = KeyRing::generate("k1");
    let u = insert_user(&pool, "alice", Some("a@example.com"), "active").await;
    let email = decl(serde_json::json!({"email": true}));
    assert!(matches!(
        mint_task_event(&pool, &ring, u, "chan", Some(&email), 10).await,
        Err(ClaimsMintError::TooLarge(_))
    ));
    let r = mint_workload_identity(WorkloadIdentityRequest {
        pool: &pool,
        keyring: &ring,
        principal: PrincipalId(u),
        context: ClaimsContext::Channel(""),
        conversation_ref: "",
        audience: "echo",
        decl: None,
        ttl: Duration::from_secs(60),
        max_bytes: 4096,
        workload: "task_event:echo",
        purpose: Some(kubeclaw_broker::TASK_EVENT_PURPOSE),
    })
    .await;
    assert!(
        matches!(r, Err(ClaimsMintError::Internal(_))),
        "a purpose never turns an empty channel into service mode"
    );
}

/// BLOCKER (docs/specs/2026-10-30-v2-mandatory-hook-coverage.md 4.4a, D15): the anonymous principal holds no grants and cannot be
/// bound, so it is exactly the principal an `all` guard exists for. Its identity token must mint with a non-empty claims declaration.
#[tokio::test]
async fn an_all_scope_guard_with_declared_identity_claims_mints_for_the_anonymous_principal() {
    let (pool, _c) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "verified", "oidc_jwt").await;
    insert_channel(&pool, "unverified", "none").await;
    let ring = KeyRing::generate("k1");
    let anon = kubeclaw_store::ANONYMOUS_PRINCIPAL;
    let all = decl(serde_json::json!({"username": true, "email": true, "groups": true}));
    // a verified channel: the declaration is disclosed from the anonymous user row (username 'anonymous', no email, no groups)
    let v = verify(&ring, &mint(&pool, &ring, anon, "verified", Some(&all), 4096).await.expect("mints on a verified channel"));
    assert_eq!(v.principal, anon.to_string());
    assert_eq!(v.channel_verified, Some(true));
    assert_eq!(v.username.as_deref(), Some("anonymous"));
    assert_eq!(v.email, Some(None), "declared, no email on record");
    assert_eq!(v.groups, Some(vec![]), "declared, no memberships");
    // an unverified channel (where an anonymous sender normally arrives): the D4 suppression leaves only the flag
    let u = verify(&ring, &mint(&pool, &ring, anon, "unverified", Some(&all), 4096).await.expect("mints on an unverified channel"));
    assert_eq!((u.channel_verified, u.username, u.email, u.groups), (Some(false), None, None, None));
    // an operator who DISABLED the anonymous user gets PrincipalUnavailable, and enabling it again restores the mint (the control)
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#).bind(anon).execute(&pool).await.unwrap();
    assert!(matches!(
        mint(&pool, &ring, anon, "verified", Some(&all), 4096).await,
        Err(ClaimsMintError::PrincipalUnavailable)
    ));
    assert!(mint(&pool, &ring, anon, "verified", None, 4096).await.is_ok(), "an empty declaration reads nothing about the principal");
    sqlx::query(r#"UPDATE "user" SET status = 'active' WHERE id = $1"#).bind(anon).execute(&pool).await.unwrap();
    assert!(mint(&pool, &ring, anon, "verified", Some(&all), 4096).await.is_ok());
}

/// A kind-only declaration is non-empty (it mints) but reads no principal attribute: an INACTIVE principal still gets a token
/// (the claim is about the conversation), and no username/email/groups member appears. Control: a username declaration for the
/// same disabled principal is still refused.
#[tokio::test]
async fn kind_only_declaration_does_not_load_the_principal() {
    let (pool, _c) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "chan", "oidc_jwt").await;
    let ring = KeyRing::generate("k1");
    let ghost = insert_user(&pool, "ghost", None, "disabled").await;
    let kind_only = decl(serde_json::json!({"conversation_kind": true}));
    let m = mint(&pool, &ring, ghost, "chan", Some(&kind_only), 4096)
        .await
        .expect("a kind-only mint never reads, and never fails on, the principal row");
    let c = verify(&ring, &m);
    assert_eq!((c.username, c.email, c.groups), (None, None, None));
    assert_eq!(c.channel_verified, Some(true));
    let user = decl(serde_json::json!({"username": true}));
    assert!(matches!(
        mint(&pool, &ring, ghost, "chan", Some(&user), 4096).await,
        Err(ClaimsMintError::PrincipalUnavailable)
    ));
}

// ---------- conversation_kind (docs/specs/2026-10-30-v2-conversation-context.md 4.3) ----------

async fn set_conversation(pool: &PgPool, chan: &str, conv_ref: &str, kind: Option<i16>) {
    sqlx::query("INSERT INTO conversation (channel_instance_id, conversation_ref, kind) VALUES ($1, $2, $3)")
        .bind(chan)
        .bind(conv_ref)
        .bind(kind)
        .execute(pool)
        .await
        .unwrap();
}

async fn mint_kind(pool: &PgPool, ring: &KeyRing, principal: Uuid, context: ClaimsContext<'_>, conv_ref: &str) -> Result<MintedIdentity, ClaimsMintError> {
    let d = decl(serde_json::json!({"conversation_kind": true}));
    mint_workload_identity(WorkloadIdentityRequest {
        pool,
        keyring: ring,
        principal: PrincipalId(principal),
        context,
        conversation_ref: conv_ref,
        audience: "echo",
        decl: Some(&d),
        ttl: Duration::from_secs(60),
        max_bytes: 4096,
        workload: "capability:echo",
        purpose: None,
    })
    .await
}

/// "direct" ONLY for a stored kind 1. NULL, 2, no row, service mode and an empty ref are all "group".
#[tokio::test]
async fn kind_claim_is_direct_only_for_stored_direct() {
    let (pool, _c) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "chan", "oidc_jwt").await;
    let ring = KeyRing::generate("k1");
    let u = insert_user(&pool, "alice", None, "active").await;
    set_conversation(&pool, "chan", "direct-room", Some(1)).await;
    set_conversation(&pool, "chan", "group-room", Some(2)).await;
    set_conversation(&pool, "chan", "old-room", None).await;
    set_conversation(&pool, "chan", "", Some(1)).await; // pathological: a row with an EMPTY ref must still not read direct
    let channel = ClaimsContext::Channel("chan");
    for (label, context, conv_ref, want) in [
        ("stored DIRECT", channel, "direct-room", "direct"),
        ("stored GROUP", channel, "group-room", "group"),
        ("pre-migration NULL", channel, "old-room", "group"),
        ("no conversation row", channel, "never-created", "group"),
        ("service mode, even over a DIRECT row", ClaimsContext::Service, "direct-room", "group"),
        ("an empty ref (task events, service mints)", channel, "", "group"),
    ] {
        let c = verify(&ring, &mint_kind(&pool, &ring, u, context, conv_ref).await.unwrap_or_else(|e| panic!("{label}: {e}")));
        assert_eq!(c.conversation_kind.as_deref(), Some(want), "{label}");
    }
    // The ref is scoped to the channel instance: another instance's DIRECT room with the same ref is not this one's.
    insert_channel(&pool, "other", "oidc_jwt").await;
    let c = verify(&ring, &mint_kind(&pool, &ring, u, ClaimsContext::Channel("other"), "direct-room").await.unwrap());
    assert_eq!(c.conversation_kind.as_deref(), Some("group"), "no row under THIS instance");
    // An undeclared workload (and one declaring only other claims) gets no member at all
    let none = verify(&ring, &mint(&pool, &ring, u, "chan", None, 4096).await.unwrap());
    assert_eq!(none.conversation_kind, None);
    let other = decl(serde_json::json!({"username": true}));
    assert_eq!(verify(&ring, &mint(&pool, &ring, u, "chan", Some(&other), 4096).await.unwrap()).conversation_kind, None);
}

/// D5: the claim describes the conversation, not the principal, so an unverified channel still discloses it.
#[tokio::test]
async fn kind_is_disclosed_on_an_unverified_channel() {
    let (pool, _c) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "chan-u", "none").await;
    let ring = KeyRing::generate("k1");
    let u = insert_user(&pool, "alice", Some("a@example.com"), "active").await;
    set_conversation(&pool, "chan-u", "conv-1", Some(1)).await;
    let all = decl(serde_json::json!({"username": true, "email": true, "groups": true, "conversation_kind": true}));
    let m = mint(&pool, &ring, u, "chan-u", Some(&all), 4096).await.unwrap();
    let c = verify(&ring, &m);
    assert_eq!((c.channel_verified, c.username.clone(), c.email.clone(), c.groups.clone()), (Some(false), None, None, None), "D4 still suppresses the user attributes");
    assert_eq!(c.conversation_kind.as_deref(), Some("direct"));
    assert_eq!(m.claim_names, vec!["channel_verified", "channel_trust", "conversation_kind"], "names, never values");
}

/// A lookup error is an Internal error (no token), never a fallback to "direct" (nor a silent "group").
#[tokio::test]
async fn a_lookup_error_is_an_internal_error_never_direct() {
    let (pool, _c) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "chan", "oidc_jwt").await;
    let ring = KeyRing::generate("k1");
    let u = insert_user(&pool, "alice", None, "active").await;
    set_conversation(&pool, "chan", "conv-1", Some(1)).await;
    // control first: it mints and reads direct
    assert_eq!(verify(&ring, &mint_kind(&pool, &ring, u, ClaimsContext::Channel("chan"), "conv-1").await.unwrap()).conversation_kind.as_deref(), Some("direct"));
    // break ONLY the kind lookup (the channel lookup reads other tables)
    sqlx::query("ALTER TABLE conversation RENAME COLUMN kind TO kind_broken").execute(&pool).await.unwrap();
    let err = mint_kind(&pool, &ring, u, ClaimsContext::Channel("chan"), "conv-1").await.unwrap_err();
    assert!(matches!(err, ClaimsMintError::Internal(_)), "{err}");
    assert_eq!(err.code(), "identity_unavailable");
    // service mode and an empty ref never touch the table, so they still mint (as "group")
    assert!(mint_kind(&pool, &ring, u, ClaimsContext::Service, "conv-1").await.is_ok());
    sqlx::query("ALTER TABLE conversation RENAME COLUMN kind_broken TO kind").execute(&pool).await.unwrap();
    assert!(mint_kind(&pool, &ring, u, ClaimsContext::Channel("chan"), "conv-1").await.is_ok(), "restored");
}

/// `task/events.rs` mints with `conversation_ref: ""` (the event is principal-level), so on_task_complete reads "group" even for a
/// conversation the user only ever used directly. Accepted (spec 17); pinned so a change is deliberate.
#[tokio::test]
async fn on_task_complete_reads_group_even_for_a_direct_conversation() {
    let (pool, _c) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "chan", "oidc_jwt").await;
    let ring = KeyRing::generate("k1");
    let u = insert_user(&pool, "alice", None, "active").await;
    set_conversation(&pool, "chan", "conv-1", Some(1)).await;
    let d = decl(serde_json::json!({"conversation_kind": true}));
    let c = verify(&ring, &mint_task_event(&pool, &ring, u, "chan", Some(&d), 4096).await.unwrap());
    assert_eq!(c.purpose.as_deref(), Some("task_event"));
    assert_eq!(c.conversation_kind.as_deref(), Some("group"));
    // control: the same conversation read through a mint that carries its ref says direct
    assert_eq!(verify(&ring, &mint_kind(&pool, &ring, u, ClaimsContext::Channel("chan"), "conv-1").await.unwrap()).conversation_kind.as_deref(), Some("direct"));
}
