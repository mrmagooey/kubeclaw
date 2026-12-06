use kubeclaw_store::identity::{
    apply_fingerprint, clear_relink, decide_fingerprint, fingerprint_is_valid, get_row,
    link_identity_pinned, list_needs_relink, mark_needs_relink, needs_relink_owners, FpDecision,
    FpOutcome, Marked,
};

use kubeclaw_store::identity::{
    add_member, link_identity, oidc_source, reconcile_groups, remove_member, unlink_identity,
    AddMemberOutcome, EmptyField, InvalidProvider, LinkOutcome, SOURCE_LOCAL,
};
use kubeclaw_store::rbac::{put_role, Permission};
use kubeclaw_store::{resolve_principal, PrincipalId};
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;

async fn test_pool() -> (PgPool, kubeclaw_test_support::Guard) {
    kubeclaw_test_support::fresh_db_with(PgPoolOptions::new().max_connections(5)).await
}

async fn insert_user(pool: &PgPool) -> PrincipalId {
    let id = uuid::Uuid::new_v4();
    sqlx::query(r#"INSERT INTO "user" (id, username, status) VALUES ($1, $2, 'active')"#)
        .bind(id)
        .bind(format!("u-{id}"))
        .execute(pool)
        .await
        .expect("insert user");
    PrincipalId(id)
}

async fn insert_named_user(pool: &PgPool, username: &str) -> PrincipalId {
    let id = uuid::Uuid::new_v4();
    sqlx::query(r#"INSERT INTO "user" (id, username, status) VALUES ($1, $2, 'active')"#)
        .bind(id)
        .bind(username)
        .execute(pool)
        .await
        .expect("insert user");
    PrincipalId(id)
}

async fn add_local_membership(pool: &PgPool, user: PrincipalId, group: &str) {
    let gid: uuid::Uuid = sqlx::query_scalar(
        r#"INSERT INTO "group" (name) VALUES ($1)
           ON CONFLICT (name) DO UPDATE SET name = EXCLUDED.name RETURNING id"#,
    )
    .bind(group)
    .fetch_one(pool)
    .await
    .expect("insert group");
    sqlx::query("INSERT INTO group_member (group_id, user_id, source) VALUES ($1, $2, $3)")
        .bind(gid)
        .bind(user.0)
        .bind(SOURCE_LOCAL)
        .execute(pool)
        .await
        .expect("insert local membership");
}

async fn groups_of(pool: &PgPool, user: PrincipalId) -> Vec<String> {
    sqlx::query_scalar(
        r#"SELECT g.name FROM group_member m JOIN "group" g ON g.id = m.group_id
           WHERE m.user_id = $1 ORDER BY g.name"#,
    )
    .bind(user.0)
    .fetch_all(pool)
    .await
    .expect("query groups")
}

async fn source_of(pool: &PgPool, user: PrincipalId, group: &str) -> Option<String> {
    sqlx::query_scalar(
        r#"SELECT m.source FROM group_member m JOIN "group" g ON g.id = m.group_id
           WHERE m.user_id = $1 AND g.name = $2"#,
    )
    .bind(user.0)
    .bind(group)
    .fetch_optional(pool)
    .await
    .expect("query source")
}

/// The load-bearing test of this task.
///
/// A full reconcile must remove the memberships *this issuer* previously
/// granted and leave everything else alone. Without the `source` column it
/// could not tell the two apart, so any user who also authenticates via OIDC
/// would have their admin-assigned grants silently deleted at next login --
/// making the IdP unconditionally authoritative over local administration.
#[tokio::test]
async fn a_sync_removes_its_own_stale_memberships_but_never_a_local_one() {
    let (pool, _c) = test_pool().await;
    let alice = insert_user(&pool).await;

    add_local_membership(&pool, alice, "ops").await;
    reconcile_groups(&pool, alice, "okta", &["eng".to_string()])
        .await
        .expect("first sync");
    // Positive control: the sync really did grant something, so the removal
    // asserted below is about staleness and not about sync being broken.
    assert!(
        groups_of(&pool, alice).await.contains(&"eng".to_string()),
        "control: the issuer's claim must create its membership"
    );

    // Now the claim drops 'eng'.
    reconcile_groups(&pool, alice, "okta", &[])
        .await
        .expect("second sync");

    let groups = groups_of(&pool, alice).await;
    assert!(
        !groups.contains(&"eng".to_string()),
        "the issuer's own stale membership must be removed: {groups:?}"
    );
    assert!(
        groups.contains(&"ops".to_string()),
        "an admin-assigned membership must survive an IdP sync: {groups:?}"
    );
}

/// The two-step bug this design exists to prevent.
///
/// If the insert upserted `source`, a claim naming a group the user already
/// holds locally would quietly reassign it to the issuer -- and the *next*
/// sync, once the claim drops it, would delete an administrator's grant. The
/// damage is invisible at the moment it is done.
#[tokio::test]
async fn a_claim_naming_a_locally_held_group_leaves_its_provenance_local() {
    let (pool, _c) = test_pool().await;
    let alice = insert_user(&pool).await;
    add_local_membership(&pool, alice, "ops").await;

    reconcile_groups(&pool, alice, "okta", &["ops".to_string()])
        .await
        .expect("sync claiming ops");
    assert_eq!(
        source_of(&pool, alice, "ops").await.as_deref(),
        Some(SOURCE_LOCAL),
        "an existing local row must keep its provenance when a claim names it"
    );

    // The step that reveals the bug: drop the claim and sync again.
    reconcile_groups(&pool, alice, "okta", &[])
        .await
        .expect("sync dropping ops");
    assert!(
        groups_of(&pool, alice).await.contains(&"ops".to_string()),
        "and must therefore survive a later sync that no longer claims it"
    );
}

/// Two identity providers must not clobber each other.
#[tokio::test]
async fn two_issuers_do_not_clobber_each_others_memberships() {
    let (pool, _c) = test_pool().await;
    let alice = insert_user(&pool).await;

    reconcile_groups(&pool, alice, "okta", &["eng".to_string()])
        .await
        .expect("okta sync");
    reconcile_groups(&pool, alice, "entra", &["sales".to_string()])
        .await
        .expect("entra sync");
    // Positive control: both are present before either is dropped.
    let both = groups_of(&pool, alice).await;
    assert!(
        both.contains(&"eng".to_string()) && both.contains(&"sales".to_string()),
        "control: both issuers' memberships coexist: {both:?}"
    );

    // okta drops its claim; entra's must be untouched.
    reconcile_groups(&pool, alice, "okta", &[])
        .await
        .expect("okta drop");
    let after = groups_of(&pool, alice).await;
    assert!(
        !after.contains(&"eng".to_string()),
        "okta must remove its own: {after:?}"
    );
    assert!(
        after.contains(&"sales".to_string()),
        "okta must not remove entra's: {after:?}"
    );
    assert_eq!(
        source_of(&pool, alice, "sales").await,
        Some(oidc_source("entra")),
        "entra's row must keep its own provenance"
    );
}

use kubeclaw_store::identity::{resolve_or_provision_oidc, VerifiedOidcIdentity};

fn oidc(issuer: &str, subject: &str, email: Option<&str>) -> VerifiedOidcIdentity {
    VerifiedOidcIdentity {
        issuer: issuer.to_string(),
        subject: subject.to_string(),
        email: email.map(str::to_string),
        groups: vec![],
        email_verified: false,
    }
}

async fn grant_count(pool: &PgPool, user: PrincipalId) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM role_binding WHERE subject_kind = 'user' AND subject_id = $1",
    )
    .bind(user.0.to_string())
    .fetch_one(pool)
    .await
    .expect("count grants")
}

#[tokio::test]
async fn an_unknown_subject_provisions_a_user_with_zero_grants_and_is_idempotent() {
    let (pool, _c) = test_pool().await;
    let id = oidc("okta", "sub-1", None);

    let p = resolve_or_provision_oidc(&pool, &id)
        .await
        .expect("provision")
        .principal()
        .expect("resolved");
    assert_eq!(
        grant_count(&pool, p).await,
        0,
        "a provisioned user must hold nothing until an admin grants something"
    );

    // Positive control: a second login resolves to the SAME user rather than
    // provisioning again. Without this, the zero-grants assertion above would
    // also pass on an implementation that created a fresh user every time.
    let p2 = resolve_or_provision_oidc(&pool, &id)
        .await
        .expect("resolve")
        .principal()
        .expect("resolved");
    assert_eq!(p, p2, "the same subject must resolve to the same principal");
}

/// The load-bearing test of the M2d follow-up race fix.
///
/// Twenty rounds, each racing two concurrent `resolve_or_provision_oidc`
/// calls for a FRESH subject that neither has ever seen -- the exact
/// scenario where both calls miss the initial `resolve_principal` lookup
/// and both attempt to provision. Before the fix, the loser of each round
/// hit a hard `Err` (a unique-constraint violation) instead of resolving to
/// the winner's principal. Both calls must return `Ok` with the SAME
/// `PrincipalId`, and exactly one `user` row and one `identity` row must
/// exist for that subject afterward (no orphan `user` row left by the
/// loser).
#[tokio::test]
async fn concurrent_first_deliveries_for_a_fresh_subject_resolve_to_the_same_principal() {
    let (pool, _c) = test_pool().await;

    for round in 0..20 {
        let subject = format!("race-sub-{round}");
        let a_id = oidc("okta", &subject, None);
        let b_id = oidc("okta", &subject, None);

        let (a, b) = tokio::join!(
            resolve_or_provision_oidc(&pool, &a_id),
            resolve_or_provision_oidc(&pool, &b_id),
        );
        let a = a.unwrap_or_else(|e| panic!("round {round}: first concurrent call: {e}"))
            .principal()
            .expect("resolved");
        let b = b.unwrap_or_else(|e| panic!("round {round}: second concurrent call: {e}"))
            .principal()
            .expect("resolved");
        assert_eq!(
            a, b,
            "round {round}: both concurrent first deliveries must resolve to the same \
             principal, got a={a:?} b={b:?}"
        );

        let user_rows: i64 = sqlx::query_scalar(r#"SELECT count(*) FROM "user" WHERE id = $1"#)
            .bind(a.0)
            .fetch_one(&pool)
            .await
            .expect("count user rows");
        assert_eq!(
            user_rows, 1,
            "round {round}: exactly one user row must exist for the winning principal"
        );

        let identity_rows: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM identity WHERE provider = $1 AND subject = $2",
        )
        .bind("oidc:okta")
        .bind(&subject)
        .fetch_one(&pool)
        .await
        .expect("count identity rows");
        assert_eq!(
            identity_rows, 1,
            "round {round}: exactly one identity row must exist"
        );
    }

    // Control: existing behaviour is unchanged for a plain sequential
    // second call on its own (uncontested) fresh subject.
    let id = oidc("okta", "race-control-sequential", None);
    let p1 = resolve_or_provision_oidc(&pool, &id)
        .await
        .expect("first sequential call")
        .principal()
        .expect("resolved");
    let p2 = resolve_or_provision_oidc(&pool, &id)
        .await
        .expect("second sequential call")
        .principal()
        .expect("resolved");
    assert_eq!(
        p1, p2,
        "control: a sequential second call must still resolve to the same id"
    );
}

#[tokio::test]
async fn an_email_collision_provisions_separately_and_never_links() {
    let (pool, _c) = test_pool().await;
    let existing = uuid::Uuid::new_v4();
    sqlx::query(
        r#"INSERT INTO "user" (id, username, email, status) VALUES ($1, 'alice', $2, 'active')"#,
    )
    .bind(existing)
    .bind("a@example.com")
    .execute(&pool)
    .await
    .expect("seed local user");

    let p = resolve_or_provision_oidc(&pool, &oidc("okta", "sub-1", Some("a@example.com")))
        .await
        .expect("provision")
        .principal()
        .expect("resolved");

    assert_ne!(
        p.0, existing,
        "an OIDC subject must NOT be auto-linked to an existing account by email -- \
         linking on an email claim would let an issuer claim another issuer's users"
    );
    // Positive control: it really did provision someone, so the inequality
    // above is not passing because nothing happened.
    assert_eq!(grant_count(&pool, p).await, 0);
    let count: i64 = sqlx::query_scalar(r#"SELECT count(*) FROM "user" WHERE email = $1"#)
        .bind("a@example.com")
        .fetch_one(&pool)
        .await
        .expect("count");
    assert_eq!(
        count, 2,
        "both accounts exist, unlinked, awaiting a deliberate link"
    );
}

#[tokio::test]
async fn two_issuers_asserting_the_same_subject_string_are_different_principals() {
    // `sub` is only unique within an issuer. Treating it as globally unique
    // would let one IdP impersonate another's users by choosing a subject.
    let (pool, _c) = test_pool().await;
    let a = resolve_or_provision_oidc(&pool, &oidc("okta", "shared-sub", None))
        .await
        .expect("okta")
        .principal()
        .expect("resolved");
    let b = resolve_or_provision_oidc(&pool, &oidc("entra", "shared-sub", None))
        .await
        .expect("entra")
        .principal()
        .expect("resolved");
    assert_ne!(
        a, b,
        "the same subject from a different issuer is a different person"
    );
    // Positive control: each issuer still resolves its own consistently.
    let a2 = resolve_or_provision_oidc(&pool, &oidc("okta", "shared-sub", None))
        .await
        .expect("okta again")
        .principal()
        .expect("resolved");
    assert_eq!(a, a2);
}

/// `subject` (and `provider`, derived from `issuer`) come from a verified
/// OIDC token -- a narrower trust boundary than a tool result or a
/// schedule payload, but the same underlying failure: PostgreSQL rejects a
/// raw NUL byte in a TEXT column outright at INSERT time. Scrubbing must
/// happen consistently on BOTH the lookup and the INSERT: if only the
/// INSERT scrubbed, a subject containing a NUL byte would never match its
/// own previously-provisioned row on a second sign-in (the lookup would
/// still carry the raw byte), silently provisioning a fresh duplicate
/// principal every time instead of resolving to the one already created.
/// This test presents the exact same (unscrubbed) identity twice and
/// requires the second call to resolve, not re-provision -- the same shape
/// as `an_unknown_subject_provisions_a_user_with_zero_grants_and_is_idempotent`
/// above, just with a NUL byte in the subject.
#[tokio::test]
async fn a_subject_containing_nul_provisions_once_and_resolves_consistently() {
    let (pool, _c) = test_pool().await;
    let id = oidc("okta", "sub\u{0}one", None);

    let p = resolve_or_provision_oidc(&pool, &id)
        .await
        .expect("a NUL byte must be scrubbed, not fail the insert")
        .principal()
        .expect("resolved");

    let p2 = resolve_or_provision_oidc(&pool, &id)
        .await
        .expect("resolve")
        .principal()
        .expect("resolved");
    assert_eq!(
        p, p2,
        "a subject containing a NUL byte must resolve consistently, not provision a fresh \
         duplicate on every sign-in"
    );

    let stored_subject: String =
        sqlx::query_scalar(r#"SELECT subject FROM identity WHERE user_id = $1"#)
            .bind(p.0)
            .fetch_one(&pool)
            .await
            .expect("stored identity row");
    assert_eq!(stored_subject, "sub\u{FFFD}one");
}

/// A link then `resolve_principal` returns the user. Control: before the
/// link the identity resolves to nobody.
#[tokio::test]
async fn linking_an_identity_makes_it_resolve_to_that_user() {
    let (pool, _c) = test_pool().await;
    insert_named_user(&pool, "alice").await;

    assert_eq!(
        resolve_principal(&pool, "channel:matrix", "@alice:example.org")
            .await
            .expect("resolve before link"),
        None,
        "control: an unlinked identity must resolve to nobody"
    );

    let outcome = link_identity(&pool, "channel:matrix", "@alice:example.org", "alice")
        .await
        .expect("link");
    assert_eq!(outcome, LinkOutcome::Linked);

    assert!(
        resolve_principal(&pool, "channel:matrix", "@alice:example.org")
            .await
            .expect("resolve after link")
            .is_some(),
        "the identity must resolve to a user after linking"
    );
}

/// Linking the same pair to the SAME user again is `AlreadyLinked`, and the
/// row (and what it resolves to) is unchanged.
#[tokio::test]
async fn relinking_the_same_pair_to_the_same_user_is_already_linked_and_unchanged() {
    let (pool, _c) = test_pool().await;
    let alice = insert_named_user(&pool, "alice").await;
    link_identity(&pool, "channel:matrix", "@alice:example.org", "alice")
        .await
        .expect("first link");

    let outcome = link_identity(&pool, "channel:matrix", "@alice:example.org", "alice")
        .await
        .expect("relink same user");
    assert_eq!(outcome, LinkOutcome::AlreadyLinked);
    assert_eq!(
        resolve_principal(&pool, "channel:matrix", "@alice:example.org")
            .await
            .expect("resolve"),
        Some(alice),
        "the row must be unchanged"
    );
}

/// Linking the same pair to a DIFFERENT user is also `AlreadyLinked`, and
/// `resolve_principal` still returns the FIRST user -- no hijack. This is
/// the load-bearing test of this task: a create-only insert must never let
/// a second link steal an existing one.
#[tokio::test]
async fn linking_an_already_linked_pair_to_a_different_user_does_not_hijack_it() {
    let (pool, _c) = test_pool().await;
    let alice = insert_named_user(&pool, "alice").await;
    insert_named_user(&pool, "bob").await;
    link_identity(&pool, "channel:matrix", "@alice:example.org", "alice")
        .await
        .expect("first link");

    let outcome = link_identity(&pool, "channel:matrix", "@alice:example.org", "bob")
        .await
        .expect("attempted hijack");
    assert_eq!(outcome, LinkOutcome::AlreadyLinked);
    assert_eq!(
        resolve_principal(&pool, "channel:matrix", "@alice:example.org")
            .await
            .expect("resolve"),
        Some(alice),
        "the existing link must not be reassigned to a second, different user"
    );
}

/// An unknown username fails, and inserts no row.
#[tokio::test]
async fn linking_to_an_unknown_username_fails_and_inserts_no_row() {
    let (pool, _c) = test_pool().await;

    let result = link_identity(
        &pool,
        "channel:matrix",
        "@nobody:example.org",
        "nonexistent",
    )
    .await;
    assert!(result.is_err(), "an unknown username must be an error");

    assert_eq!(
        resolve_principal(&pool, "channel:matrix", "@nobody:example.org")
            .await
            .expect("resolve"),
        None,
        "no row must have been inserted"
    );
}

/// Unlink removes the row (`true`), then resolve is `None`; unlinking again
/// is a no-op (`false`).
#[tokio::test]
async fn unlinking_removes_the_row_and_unlinking_again_is_a_no_op() {
    let (pool, _c) = test_pool().await;
    insert_named_user(&pool, "alice").await;
    link_identity(&pool, "channel:matrix", "@alice:example.org", "alice")
        .await
        .expect("link");

    assert!(
        unlink_identity(&pool, "channel:matrix", "@alice:example.org")
            .await
            .expect("unlink"),
        "unlinking an existing link must report true"
    );
    assert_eq!(
        resolve_principal(&pool, "channel:matrix", "@alice:example.org")
            .await
            .expect("resolve"),
        None
    );
    assert!(
        !unlink_identity(&pool, "channel:matrix", "@alice:example.org")
            .await
            .expect("unlink again"),
        "unlinking a nonexistent link must report false"
    );
}

/// Unlink then relink to a SECOND user succeeds and resolves to that
/// second user -- a create-only insert never blocks a legitimate relink
/// once the old link is gone.
#[tokio::test]
async fn unlink_then_relink_to_a_different_user_resolves_to_the_new_user() {
    let (pool, _c) = test_pool().await;
    insert_named_user(&pool, "alice").await;
    let bob = insert_named_user(&pool, "bob").await;
    link_identity(&pool, "channel:matrix", "@shared:example.org", "alice")
        .await
        .expect("link alice");
    assert!(
        unlink_identity(&pool, "channel:matrix", "@shared:example.org")
            .await
            .expect("unlink")
    );

    let outcome = link_identity(&pool, "channel:matrix", "@shared:example.org", "bob")
        .await
        .expect("link bob");
    assert_eq!(outcome, LinkOutcome::Linked);
    assert_eq!(
        resolve_principal(&pool, "channel:matrix", "@shared:example.org")
            .await
            .expect("resolve"),
        Some(bob)
    );
}

/// Manual linking is scoped to channel-native identities only. Letting an
/// operator link an `oidc:` provider would let them plant a `(provider,
/// subject)` row that a victim's own OIDC login later resolves as-is --
/// `resolve_or_provision_oidc` never re-verifies how an existing row got
/// there, so this is a persistent account-takeover primitive, not a
/// theoretical one.
#[tokio::test]
async fn linking_an_oidc_provider_is_rejected_and_inserts_no_row() {
    let (pool, _c) = test_pool().await;
    insert_named_user(&pool, "alice").await;

    let err = link_identity(&pool, "oidc:https://idp/x", "victim-sub", "alice")
        .await
        .expect_err("an oidc: provider must be rejected");
    assert!(
        err.downcast_ref::<InvalidProvider>().is_some(),
        "must be rejected as an InvalidProvider, not some other error: {err}"
    );

    assert_eq!(
        resolve_principal(&pool, "oidc:https://idp/x", "victim-sub")
            .await
            .expect("resolve"),
        None,
        "no row must have been inserted"
    );
}

/// Any provider that isn't `channel:<instance>` is rejected -- not just
/// `oidc:`, so a future provider scheme doesn't slip through unnoticed.
#[tokio::test]
async fn linking_an_arbitrary_non_channel_provider_is_rejected() {
    let (pool, _c) = test_pool().await;
    insert_named_user(&pool, "alice").await;

    let err = link_identity(&pool, "foo", "sub", "alice")
        .await
        .expect_err("a non-channel: provider must be rejected");
    assert!(err.downcast_ref::<InvalidProvider>().is_some());

    assert_eq!(
        resolve_principal(&pool, "foo", "sub")
            .await
            .expect("resolve"),
        None
    );
}

/// `channel:` with an empty instance id (nothing after the colon) is
/// rejected too -- the prefix alone is not a valid instance.
#[tokio::test]
async fn linking_a_channel_provider_with_an_empty_instance_is_rejected() {
    let (pool, _c) = test_pool().await;
    insert_named_user(&pool, "alice").await;

    let err = link_identity(&pool, "channel:", "sub", "alice")
        .await
        .expect_err("channel: with an empty instance must be rejected");
    assert!(err.downcast_ref::<InvalidProvider>().is_some());

    assert_eq!(
        resolve_principal(&pool, "channel:", "sub")
            .await
            .expect("resolve"),
        None
    );
}

/// Positive control for the three rejection tests above: a well-formed
/// `channel:<instance>` provider is accepted.
#[tokio::test]
async fn linking_a_well_formed_channel_provider_is_accepted() {
    let (pool, _c) = test_pool().await;
    insert_named_user(&pool, "alice").await;

    let outcome = link_identity(&pool, "channel:matrix-1", "@alice:example.org", "alice")
        .await
        .expect("a well-formed channel: provider must be accepted");
    assert_eq!(outcome, LinkOutcome::Linked);
}

/// Unlinking an `oidc:` identity is rejected too -- the restriction is
/// symmetric, not just a one-sided write guard -- and the row (if any)
/// survives.
#[tokio::test]
async fn unlinking_an_oidc_provider_is_rejected_and_the_row_survives() {
    let (pool, _c) = test_pool().await;
    let alice = insert_named_user(&pool, "alice").await;
    // Seed an oidc: row directly (bypassing link_identity, which would
    // itself reject this provider) to prove the row really does survive
    // the rejected unlink, not merely "there was never a row to delete".
    sqlx::query("INSERT INTO identity (provider, subject, user_id) VALUES ($1, $2, $3)")
        .bind("oidc:https://idp/x")
        .bind("victim-sub")
        .bind(alice.0)
        .execute(&pool)
        .await
        .expect("seed oidc row");

    let err = unlink_identity(&pool, "oidc:https://idp/x", "victim-sub")
        .await
        .expect_err("unlinking an oidc: provider must be rejected");
    assert!(err.downcast_ref::<InvalidProvider>().is_some());

    assert_eq!(
        resolve_principal(&pool, "oidc:https://idp/x", "victim-sub")
            .await
            .expect("resolve"),
        Some(alice),
        "the row must survive a rejected unlink"
    );
}

/// An empty `subject` is rejected, with no row inserted. Checks the
/// specific error type, not just "some error" -- an empty subject could
/// otherwise pass this test for the wrong reason (e.g. an unrelated
/// database error), the same gap `linking_an_empty_username_is_rejected`
/// below closes for `username`.
#[tokio::test]
async fn linking_an_empty_subject_is_rejected() {
    let (pool, _c) = test_pool().await;
    insert_named_user(&pool, "alice").await;

    let err = link_identity(&pool, "channel:matrix-1", "", "alice")
        .await
        .expect_err("an empty subject must be rejected");
    assert!(err.downcast_ref::<EmptyField>().is_some());

    assert_eq!(
        resolve_principal(&pool, "channel:matrix-1", "")
            .await
            .expect("resolve"),
        None,
        "no row must have been inserted"
    );
}

/// `Channel:matrix` (wrong case on the literal prefix) is rejected -- the
/// match against `channel:` is case-sensitive, not case-folded.
#[tokio::test]
async fn linking_a_provider_with_wrong_case_prefix_is_rejected() {
    let (pool, _c) = test_pool().await;
    insert_named_user(&pool, "alice").await;

    let err = link_identity(&pool, "Channel:matrix", "sub", "alice")
        .await
        .expect_err("a wrong-case prefix must be rejected");
    assert!(err.downcast_ref::<InvalidProvider>().is_some());

    assert_eq!(
        resolve_principal(&pool, "Channel:matrix", "sub")
            .await
            .expect("resolve"),
        None,
        "no row must have been inserted"
    );
}

/// ` channel:matrix` (leading whitespace before the prefix) is rejected --
/// `strip_prefix` requires the prefix to start at byte 0.
#[tokio::test]
async fn linking_a_provider_with_leading_whitespace_is_rejected() {
    let (pool, _c) = test_pool().await;
    insert_named_user(&pool, "alice").await;

    let err = link_identity(&pool, " channel:matrix", "sub", "alice")
        .await
        .expect_err("leading whitespace before the prefix must be rejected");
    assert!(err.downcast_ref::<InvalidProvider>().is_some());

    assert_eq!(
        resolve_principal(&pool, " channel:matrix", "sub")
            .await
            .expect("resolve"),
        None,
        "no row must have been inserted"
    );
}

/// `channel: ` -- the prefix followed by a single space and nothing else --
/// is a whitespace-only instance id, rejected the same as `channel:` with
/// nothing after it at all.
#[tokio::test]
async fn linking_a_provider_with_a_whitespace_only_instance_is_rejected() {
    let (pool, _c) = test_pool().await;
    insert_named_user(&pool, "alice").await;

    let err = link_identity(&pool, "channel: ", "sub", "alice")
        .await
        .expect_err("a whitespace-only instance id must be rejected");
    assert!(err.downcast_ref::<InvalidProvider>().is_some());

    assert_eq!(
        resolve_principal(&pool, "channel: ", "sub")
            .await
            .expect("resolve"),
        None,
        "no row must have been inserted"
    );
}

/// A whitespace-only `subject` (e.g. a single space) is rejected the same
/// as a truly empty one -- trimmed for the check, but the check alone;
/// `linking_an_empty_subject_is_rejected` above covers the genuinely-empty
/// case, this is its whitespace-only sibling.
#[tokio::test]
async fn linking_a_whitespace_only_subject_is_rejected() {
    let (pool, _c) = test_pool().await;
    insert_named_user(&pool, "alice").await;

    let err = link_identity(&pool, "channel:matrix-1", "   ", "alice")
        .await
        .expect_err("a whitespace-only subject must be rejected");
    assert!(err.downcast_ref::<EmptyField>().is_some());

    assert_eq!(
        resolve_principal(&pool, "channel:matrix-1", "   ")
            .await
            .expect("resolve"),
        None,
        "no row must have been inserted"
    );
}

/// A whitespace-only `username` is rejected the same as a truly empty one.
#[tokio::test]
async fn linking_a_whitespace_only_username_is_rejected() {
    let (pool, _c) = test_pool().await;

    let err = link_identity(&pool, "channel:matrix-1", "@alice:example.org", "   ")
        .await
        .expect_err("a whitespace-only username must be rejected");
    assert!(err.downcast_ref::<EmptyField>().is_some());

    assert_eq!(
        resolve_principal(&pool, "channel:matrix-1", "@alice:example.org")
            .await
            .expect("resolve"),
        None
    );
}

/// Positive control for both whitespace-only tests above: a normal,
/// non-whitespace subject and username are accepted -- proving the
/// rejections above are about whitespace-only values specifically, not
/// that `link_identity` now rejects everything.
#[tokio::test]
async fn linking_a_normal_subject_and_username_is_still_accepted() {
    let (pool, _c) = test_pool().await;
    insert_named_user(&pool, "alice").await;

    let outcome = link_identity(&pool, "channel:matrix-1", "@alice:example.org", "alice")
        .await
        .expect("a normal subject/username must be accepted");
    assert_eq!(outcome, LinkOutcome::Linked);
}

/// An empty `username` is rejected, with no row inserted.
///
/// Must be the `EmptyField` error specifically, not merely `is_err()`: an
/// empty username also happens to match no `user` row, so a validation-free
/// implementation would still return `Err(UnknownUsername)` here and this
/// test would pass for the wrong reason -- proving nothing about whether
/// empty usernames are actually validated up front.
#[tokio::test]
async fn linking_an_empty_username_is_rejected() {
    let (pool, _c) = test_pool().await;

    let err = link_identity(&pool, "channel:matrix-1", "@alice:example.org", "")
        .await
        .expect_err("an empty username must be rejected");
    assert!(
        err.downcast_ref::<EmptyField>().is_some(),
        "must be rejected as EmptyField, not e.g. UnknownUsername (an empty username \
         coincidentally matches no user row too): {err}"
    );

    assert_eq!(
        resolve_principal(&pool, "channel:matrix-1", "@alice:example.org")
            .await
            .expect("resolve"),
        None
    );
}

// ---------- add_member/remove_member TOCTOU-safety (S3-T2 code-quality
// review, Important finding) ----------
//
// `identity::add_member`/`remove_member`'s own doc comments claim, at
// length, "TOCTOU-safety, generalising `rbac::create_binding`'s pattern to
// 'possibly more than one role'" -- but until now nothing actually proved
// it live. This codebase already has the established pattern for exactly
// this claim on the single-lock case: `crates/store/tests/rbac_bindings.rs
// ::create_binding_checks_the_permissions_as_of_the_lock_not_a_stale_read`
// and `crates/store/tests/rbac_roles.rs::
// delete_role_checks_the_permissions_as_of_the_lock_not_a_stale_read` (hold
// the advisory lock on a second connection, widen the permission set
// *uncommitted*, poll `pg_locks` for a genuinely-blocked waiter, commit,
// assert the spawned call saw the WIDENED set). The two tests below adapt
// that exact pattern to `add_member`'s/`remove_member`'s own lock, which is
// new surface the single-lock precedent tests cannot exercise: `group:
// <name>` first (uncontended here, since nothing else touches it), then a
// LOOP over every currently-bound role's `role:<name>` lock -- this is
// what actually gets contended and proven below.

/// Seeds a role carrying exactly `(verb, resource)`, bound directly to the
/// group named `group_name` (creating the group if it does not exist yet,
/// mirroring `rbac::create_binding`'s own group-upsert arm) -- a
/// fixture-level shortcut, since these tests are about `add_member`/
/// `remove_member`'s lock-then-check ordering, not role/binding
/// administration in their own right.
async fn seed_role_bound_to_group(
    pool: &PgPool,
    role_name: &str,
    verb: &str,
    resource: &str,
    group_name: &str,
) {
    put_role(
        pool,
        role_name,
        &[Permission {
            verb: verb.to_string(),
            resource: resource.to_string(),
        }],
    )
    .await
    .expect("put_role");
    let role_id: uuid::Uuid = sqlx::query_scalar("SELECT id FROM role WHERE name = $1")
        .bind(role_name)
        .fetch_one(pool)
        .await
        .expect("role id");
    let group_id: uuid::Uuid = sqlx::query_scalar(
        r#"INSERT INTO "group" (name) VALUES ($1)
           ON CONFLICT (name) DO UPDATE SET name = EXCLUDED.name RETURNING id"#,
    )
    .bind(group_name)
    .fetch_one(pool)
    .await
    .expect("insert group");
    sqlx::query(
        "INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, 'group', $2)",
    )
    .bind(role_id)
    .bind(group_id.to_string())
    .execute(pool)
    .await
    .expect("bind role to group");
}

/// Polls `pg_locks` for a NOT-granted advisory-lock row -- direct proof a
/// concurrently-spawned call is genuinely blocked waiting on an advisory
/// lock, not merely slow to reach the assertion. Shared shape with
/// `rbac_bindings.rs`'s identical inline loop; kept as a private per-file
/// helper. Scoped to the CURRENT database: `pg_locks` is server-wide and the
/// shared test-support server runs other tests' databases concurrently.
async fn wait_for_a_blocked_advisory_waiter(pool: &PgPool) -> bool {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        let waiting: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE locktype = 'advisory' AND NOT granted AND database = (SELECT oid FROM pg_database WHERE datname = current_database()))",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        if waiting {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    false
}

/// `add_member`'s TOCTOU claim, live-tested: connection A holds the EXACT
/// `role:toctou-add-role` advisory lock `add_member`'s role-lock loop must
/// acquire for the one role bound to `toctou-add-group`, and widens that
/// role's permissions inside the same uncommitted transaction. The spawned
/// `add_member` call is observed genuinely blocked (via `pg_locks`) before
/// connection A commits and releases the lock -- proving `add_member`'s
/// `check` closure receives the WIDENED permission set (the one committed
/// under the lock), not a stale read taken before the lock was acquired.
#[tokio::test]
async fn add_member_checks_the_permissions_as_of_the_lock_not_a_stale_read() {
    let (pool, _c) = test_pool().await;
    seed_role_bound_to_group(
        &pool,
        "toctou-add-role",
        "invoke",
        "tool:x",
        "toctou-add-group",
    )
    .await;
    insert_named_user(&pool, "toctou-add-target").await;

    let role_id: uuid::Uuid =
        sqlx::query_scalar("SELECT id FROM role WHERE name = 'toctou-add-role'")
            .fetch_one(&pool)
            .await
            .unwrap();

    // Connection A: hold the exact role:toctou-add-role advisory lock
    // add_member's role-lock loop takes, on its own transaction, and widen
    // the role's permissions inside that same (uncommitted) transaction.
    let mut lock_tx = pool.begin().await.expect("begin lock-holding tx");
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind("role:toctou-add-role")
        .execute(&mut *lock_tx)
        .await
        .expect("acquire the role:toctou-add-role advisory lock");
    sqlx::query(
        "INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, 'admin', 'admin:*')",
    )
    .bind(role_id)
    .execute(&mut *lock_tx)
    .await
    .expect("widen the role's permissions under the lock, uncommitted");

    let seen: std::sync::Arc<std::sync::Mutex<Option<Vec<Permission>>>> =
        std::sync::Arc::new(std::sync::Mutex::new(None));
    let seen2 = seen.clone();
    let pool2 = pool.clone();
    let handle = tokio::spawn(async move {
        add_member(
            &pool2,
            "toctou-add-group",
            "toctou-add-target",
            move |permissions| {
                *seen2.lock().unwrap() = Some(permissions.to_vec());
                Ok(())
            },
        )
        .await
    });

    assert!(
        wait_for_a_blocked_advisory_waiter(&pool).await,
        "add_member(\"toctou-add-group\", ...) must be observed blocked in pg_locks waiting on \
         the role:toctou-add-role advisory lock while connection A still holds it"
    );

    // Commit the widening and release the lock; the spawned add_member
    // must now proceed, load the WIDENED permissions under its own lock
    // acquisition, and pass them to `check`.
    lock_tx
        .commit()
        .await
        .expect("commit the widened permissions and release the lock");
    let result: anyhow::Result<AddMemberOutcome> =
        tokio::time::timeout(std::time::Duration::from_secs(5), handle)
            .await
            .expect("add_member must complete shortly after the lock is released")
            .expect("task must not panic");
    assert_eq!(
        result.unwrap(),
        AddMemberOutcome::Added,
        "add_member must succeed once the lock is free"
    );

    let observed = seen
        .lock()
        .unwrap()
        .clone()
        .expect("the check closure must have been called");
    assert!(
        observed
            .iter()
            .any(|p| p.verb == "admin" && p.resource == "admin:*"),
        "add_member's check closure must see the WIDENED permission set (the one committed \
         under the lock), not a stale pre-widen read: {observed:?}"
    );
}

/// `remove_member`'s TOCTOU claim, live-tested -- the DELETE-side half of
/// the S3-T2 correction (306c7b7) that made removal escalation-guarded the
/// same way addition is. Identical shape to the `add_member` test above,
/// except the target user already holds a `'local'` membership in the
/// group before the race starts (`remove_member` removes it, rather than
/// creating it), and the group is bound to a DIFFERENT role/name pair so
/// the two tests' fixtures can never collide inside the same test binary.
#[tokio::test]
async fn remove_member_checks_the_permissions_as_of_the_lock_not_a_stale_read() {
    let (pool, _c) = test_pool().await;
    seed_role_bound_to_group(
        &pool,
        "toctou-remove-role",
        "invoke",
        "tool:x",
        "toctou-remove-group",
    )
    .await;
    let target = insert_named_user(&pool, "toctou-remove-target").await;
    add_local_membership(&pool, target, "toctou-remove-group").await;

    let role_id: uuid::Uuid =
        sqlx::query_scalar("SELECT id FROM role WHERE name = 'toctou-remove-role'")
            .fetch_one(&pool)
            .await
            .unwrap();

    let mut lock_tx = pool.begin().await.expect("begin lock-holding tx");
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind("role:toctou-remove-role")
        .execute(&mut *lock_tx)
        .await
        .expect("acquire the role:toctou-remove-role advisory lock");
    sqlx::query(
        "INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, 'admin', 'admin:*')",
    )
    .bind(role_id)
    .execute(&mut *lock_tx)
    .await
    .expect("widen the role's permissions under the lock, uncommitted");

    let seen: std::sync::Arc<std::sync::Mutex<Option<Vec<Permission>>>> =
        std::sync::Arc::new(std::sync::Mutex::new(None));
    let seen2 = seen.clone();
    let pool2 = pool.clone();
    let handle = tokio::spawn(async move {
        remove_member(
            &pool2,
            "toctou-remove-group",
            "toctou-remove-target",
            move |permissions| {
                *seen2.lock().unwrap() = Some(permissions.to_vec());
                Ok(())
            },
        )
        .await
    });

    assert!(
        wait_for_a_blocked_advisory_waiter(&pool).await,
        "remove_member(\"toctou-remove-group\", ...) must be observed blocked in pg_locks \
         waiting on the role:toctou-remove-role advisory lock while connection A still holds it"
    );

    lock_tx
        .commit()
        .await
        .expect("commit the widened permissions and release the lock");
    let result: anyhow::Result<bool> =
        tokio::time::timeout(std::time::Duration::from_secs(5), handle)
            .await
            .expect("remove_member must complete shortly after the lock is released")
            .expect("task must not panic");
    assert!(
        result.unwrap(),
        "remove_member must succeed (the membership existed) once the lock is free"
    );

    let observed = seen
        .lock()
        .unwrap()
        .clone()
        .expect("the check closure must have been called");
    assert!(
        observed
            .iter()
            .any(|p| p.verb == "admin" && p.resource == "admin:*"),
        "remove_member's check closure must see the WIDENED permission set (the one committed \
         under the lock), not a stale pre-widen read: {observed:?}"
    );
}

#[test]
fn decide_table() {
    assert_eq!(
        decide_fingerprint(None, ""),
        FpDecision::Skip,
        "nothing asserted: skip, even for a NULL row"
    );
    assert_eq!(
        decide_fingerprint(Some("a"), ""),
        FpDecision::Skip,
        "nothing asserted on a pinned row: unprotected"
    );
    assert_eq!(decide_fingerprint(None, "a"), FpDecision::Pin);
    assert_eq!(decide_fingerprint(Some("a"), "a"), FpDecision::Same);
    assert_eq!(decide_fingerprint(Some("a"), "b"), FpDecision::Mismatch);
    assert_eq!(
        decide_fingerprint(Some("a"), "A"),
        FpDecision::Mismatch,
        "byte-exact, no case folding"
    );
}

#[test]
fn fingerprint_validity_bounds_length_and_rejects_control_characters() {
    assert!(fingerprint_is_valid("") && fingerprint_is_valid(&"a".repeat(256)));
    assert!(
        !fingerprint_is_valid(&"a".repeat(257)),
        "257 bytes is refused, never truncated"
    );
    for bad in ["a\0b", "a\nb", "\u{7f}", "tab\there"] {
        assert!(!fingerprint_is_valid(bad), "{bad:?}");
    }
    assert!(
        !fingerprint_is_valid(&"é".repeat(129)),
        "the bound is BYTES: 129 two-byte characters = 258"
    );
}

async fn linked(pool: &PgPool, provider: &str, subject: &str, username: &str) -> PrincipalId {
    let u = insert_named_user(pool, username).await;
    link_identity_pinned(pool, provider, subject, username, None)
        .await
        .unwrap();
    u
}

#[tokio::test]
async fn resolve_principal_returns_none_for_a_needs_relink_row_and_get_row_still_sees_it() {
    let (pool, _c) = test_pool().await;
    let u = linked(&pool, "channel:dev", "aci-1", "relink-u").await;
    assert_eq!(
        resolve_principal(&pool, "channel:dev", "aci-1")
            .await
            .unwrap(),
        Some(u),
        "control: resolves before the flag"
    );
    assert_eq!(
        mark_needs_relink(&pool, "channel:dev", "aci-1")
            .await
            .unwrap(),
        Marked::NewlySet(u.0)
    );
    assert_eq!(
        resolve_principal(&pool, "channel:dev", "aci-1")
            .await
            .unwrap(),
        None,
        "a flagged identity does not resolve for turns"
    );
    let row = get_row(&pool, "channel:dev", "aci-1")
        .await
        .unwrap()
        .expect("the admin lookup is UNFILTERED");
    assert_eq!((row.user_id, row.needs_relink), (u.0, true));
    assert_eq!(
        mark_needs_relink(&pool, "channel:dev", "aci-1")
            .await
            .unwrap(),
        Marked::AlreadySet(u.0)
    );
    assert_eq!(
        mark_needs_relink(&pool, "channel:dev", "nobody")
            .await
            .unwrap(),
        Marked::NoSuchRow
    );
    assert_eq!(
        mark_needs_relink(&pool, "oidc:iss", "x").await.unwrap(),
        Marked::NoSuchRow,
        "never an OIDC provider"
    );
}

/// M4: nothing presented takes the plain-read path, yet a flagged row still answers Flagged (never Unprotected).
#[tokio::test]
async fn apply_fingerprint_with_nothing_presented_still_reports_a_flagged_row() {
    let (pool, _c) = test_pool().await;
    linked(&pool, "channel:dev", "aci-e", "fp-e").await;
    let mut asked = false;
    assert_eq!(
        apply_fingerprint(&pool, "channel:dev", "aci-e", "", || {
            asked = true;
            true
        })
        .await
        .unwrap(),
        FpOutcome::Unprotected
    );
    mark_needs_relink(&pool, "channel:dev", "aci-e")
        .await
        .unwrap();
    assert_eq!(
        apply_fingerprint(&pool, "channel:dev", "aci-e", "", || true)
            .await
            .unwrap(),
        FpOutcome::Flagged { persisted: false }
    );
    assert_eq!(
        apply_fingerprint(&pool, "channel:dev", "no-such", "", || true)
            .await
            .unwrap(),
        FpOutcome::Unprotected
    );
    assert!(!asked, "the limiter is never asked without a mismatch");
}

#[tokio::test]
async fn apply_fingerprint_walks_pin_same_and_mismatch_and_asks_the_limiter_only_on_mismatch() {
    let (pool, _c) = test_pool().await;
    linked(&pool, "channel:dev", "aci-1", "fp-u").await;
    let mut asked = 0;
    assert_eq!(
        apply_fingerprint(&pool, "channel:dev", "aci-1", "", || {
            asked += 1;
            true
        })
        .await
        .unwrap(),
        FpOutcome::Unprotected
    );
    assert_eq!(
        apply_fingerprint(&pool, "channel:dev", "aci-1", "fp-A", || {
            asked += 1;
            true
        })
        .await
        .unwrap(),
        FpOutcome::Pinned
    );
    assert_eq!(
        apply_fingerprint(&pool, "channel:dev", "aci-1", "fp-A", || {
            asked += 1;
            true
        })
        .await
        .unwrap(),
        FpOutcome::Same
    );
    assert_eq!(asked, 0, "the limiter is consulted only on a mismatch");
    // Declined flag: the caller still treats the message as anonymous, but nothing is persisted.
    assert_eq!(
        apply_fingerprint(&pool, "channel:dev", "aci-1", "fp-B", || false)
            .await
            .unwrap(),
        FpOutcome::Flagged { persisted: false }
    );
    assert!(
        !get_row(&pool, "channel:dev", "aci-1")
            .await
            .unwrap()
            .unwrap()
            .needs_relink
    );
    assert_eq!(
        apply_fingerprint(&pool, "channel:dev", "aci-1", "fp-B", || true)
            .await
            .unwrap(),
        FpOutcome::Flagged { persisted: true }
    );
    let row = get_row(&pool, "channel:dev", "aci-1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (row.fingerprint.as_deref(), row.needs_relink),
        (Some("fp-A"), true),
        "the OLD fingerprint is kept; the new one is not trusted"
    );
    // No row at all: nothing to protect.
    assert_eq!(
        apply_fingerprint(&pool, "channel:dev", "ghost", "fp-A", || true)
            .await
            .unwrap(),
        FpOutcome::Unprotected
    );
}

#[tokio::test]
async fn concurrent_first_messages_pin_exactly_once() {
    let (pool, _c) = test_pool().await;
    linked(&pool, "channel:dev", "aci-1", "race-u").await;
    let (p1, p2) = (pool.clone(), pool.clone());
    let a = tokio::spawn(async move {
        apply_fingerprint(&p1, "channel:dev", "aci-1", "fp-X", || true)
            .await
            .unwrap()
    });
    let b = tokio::spawn(async move {
        apply_fingerprint(&p2, "channel:dev", "aci-1", "fp-X", || true)
            .await
            .unwrap()
    });
    let mut got = [a.await.unwrap(), b.await.unwrap()];
    got.sort_by_key(|o| format!("{o:?}"));
    assert_eq!(
        got,
        [FpOutcome::Pinned, FpOutcome::Same],
        "one pins, the other compares (FOR UPDATE serialises them)"
    );
    assert_eq!(
        get_row(&pool, "channel:dev", "aci-1")
            .await
            .unwrap()
            .unwrap()
            .fingerprint
            .as_deref(),
        Some("fp-X")
    );
}

#[tokio::test]
async fn link_identity_pinned_stores_the_fingerprint_and_plain_link_stores_none() {
    let (pool, _c) = test_pool().await;
    insert_named_user(&pool, "pin-u").await;
    assert_eq!(
        link_identity_pinned(&pool, "channel:dev", "aci-1", "pin-u", Some("fp-1"))
            .await
            .unwrap(),
        LinkOutcome::Linked
    );
    assert_eq!(
        get_row(&pool, "channel:dev", "aci-1")
            .await
            .unwrap()
            .unwrap()
            .fingerprint
            .as_deref(),
        Some("fp-1")
    );
    assert_eq!(
        link_identity(&pool, "channel:dev", "aci-2", "pin-u")
            .await
            .unwrap(),
        LinkOutcome::Linked
    );
    assert_eq!(
        get_row(&pool, "channel:dev", "aci-2")
            .await
            .unwrap()
            .unwrap()
            .fingerprint,
        None
    );
}

#[tokio::test]
async fn clear_relink_keeps_fingerprints_filters_by_provider_and_subject_and_list_shows_only_flagged_rows(
) {
    let (pool, _c) = test_pool().await;
    for (p, s, u) in [
        ("channel:dev", "a", "u1"),
        ("channel:dev", "b", "u2"),
        ("channel:other", "a", "u3"),
    ] {
        insert_named_user(&pool, u).await;
        link_identity_pinned(&pool, p, s, u, Some("fp"))
            .await
            .unwrap();
        mark_needs_relink(&pool, p, s).await.unwrap();
    }
    insert_named_user(&pool, "u4").await;
    link_identity(&pool, "channel:dev", "healthy", "u4")
        .await
        .unwrap();
    let listed = list_needs_relink(&pool, Some("channel:dev")).await.unwrap();
    assert_eq!(
        listed
            .iter()
            .map(|e| e.subject.as_str())
            .collect::<Vec<_>>(),
        ["a", "b"],
        "only flagged rows of THIS provider"
    );
    assert!(listed.iter().all(|e| e.fingerprint_pinned));
    assert_eq!(
        list_needs_relink(&pool, None).await.unwrap().len(),
        3,
        "control: no filter lists every instance"
    );
    let owners = needs_relink_owners(&pool, "channel:dev").await.unwrap();
    assert_eq!(
        clear_relink(&pool, "channel:dev", Some("a"), &[])
            .await
            .unwrap(),
        0,
        "a row whose owner was not checked is never cleared"
    );
    assert_eq!(
        clear_relink(&pool, "channel:dev", Some("a"), &owners)
            .await
            .unwrap(),
        1,
        "per-identity form"
    );
    assert_eq!(
        clear_relink(&pool, "channel:dev", None, &owners)
            .await
            .unwrap(),
        1,
        "bulk form clears the rest of the instance only"
    );
    assert_eq!(
        list_needs_relink(&pool, None).await.unwrap().len(),
        1,
        "the other instance's flag is untouched"
    );
    assert_eq!(
        get_row(&pool, "channel:dev", "a")
            .await
            .unwrap()
            .unwrap()
            .fingerprint
            .as_deref(),
        Some("fp"),
        "fingerprints stay so a changed key flags again"
    );
}

#[tokio::test]
async fn apply_fingerprint_on_an_already_flagged_row_is_never_unprotected() {
    let (pool, _c) = test_pool().await;
    linked(&pool, "channel:dev", "aci-1", "flagged-u").await;
    linked(&pool, "channel:dev", "aci-2", "unflagged-u").await;
    mark_needs_relink(&pool, "channel:dev", "aci-1")
        .await
        .unwrap();
    // Flagged between resolve and lock: anonymous outcome, with or without a fingerprint, and nothing is pinned.
    for fp in ["", "fp-A"] {
        assert_eq!(
            apply_fingerprint(&pool, "channel:dev", "aci-1", fp, || true)
                .await
                .unwrap(),
            FpOutcome::Flagged { persisted: false },
            "{fp:?}"
        );
    }
    assert_eq!(
        get_row(&pool, "channel:dev", "aci-1")
            .await
            .unwrap()
            .unwrap()
            .fingerprint,
        None
    );
    // Positive control: an unflagged row behaves as before.
    assert_eq!(
        apply_fingerprint(&pool, "channel:dev", "aci-2", "", || true)
            .await
            .unwrap(),
        FpOutcome::Unprotected
    );
}

#[tokio::test]
async fn group_members_page_walks_every_member_once_in_username_order() {
    use kubeclaw_test_support::fixtures::{add_member, insert_user};
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    for (i, name) in ["m-d", "m-a", "m-c", "m-b", "m-e"].iter().enumerate() {
        let u = insert_user(&pool, name, None, "active").await;
        add_member(&pool, u, "devs", if i % 2 == 0 { "local" } else { "oidc" }).await;
    }
    let (mut seen, mut after) = (Vec::new(), None);
    loop {
        let rows = kubeclaw_store::identity::get_group_members_page(&pool, "devs", after, 3)
            .await
            .unwrap()
            .expect("the group exists");
        let more = rows.len() > 2;
        seen.extend(rows.iter().take(2).map(|m| m.username.clone()));
        match (more, rows.get(1)) {
            (true, Some(last)) => after = Some((last.username.clone(), last.source.clone())),
            _ => break,
        }
    }
    assert_eq!(seen, ["m-a", "m-b", "m-c", "m-d", "m-e"]);
    assert!(kubeclaw_store::identity::get_group_members_page(&pool, "nope", None, 3).await.unwrap().is_none());
}
