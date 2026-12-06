//! Delegated access grants (docs/specs/2026-12-05-v2-delegated-access.md D1, D2, D11, D13): the store layer.

use kubeclaw_store::access_grant::{
    self as ag, CreateOutcome, GrantRow, ListFilter, NewGrant, Refusal, Scope,
};
use kubeclaw_store::principal_erase::erase_principal_rows;
use kubeclaw_store::PrincipalId;
use kubeclaw_test_support::fixtures::insert_user;
use sqlx::PgPool;
use uuid::Uuid;

struct World {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    op: Uuid,
    alice: Uuid,
    bob: Uuid,
}

async fn world() -> World {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let op = insert_user(&pool, "op", None, "active").await;
    let alice = insert_user(&pool, "alice", None, "active").await;
    let bob = insert_user(&pool, "bob", None, "active").await;
    World {
        pool,
        _g,
        op,
        alice,
        bob,
    }
}

fn grant(w: &World, delegate: Uuid, target: Uuid) -> NewGrant {
    NewGrant {
        delegate_id: delegate,
        target_id: target,
        scopes: vec![Scope::ApprovalsRead],
        granted_by: w.op,
        reason: "team lead".into(),
        expires_at: None,
    }
}

async fn created(w: &World, new: NewGrant) -> GrantRow {
    match ag::create(&w.pool, &new).await.unwrap() {
        CreateOutcome::Created(r) => *r,
        other => panic!("expected Created, got {other:?}"),
    }
}

/// Moves a grant's expiry into the past (no wall-clock waiting).
async fn expire(w: &World, id: Uuid) {
    sqlx::query("UPDATE access_grant SET expires_at = now() - interval '1 second' WHERE id = $1")
        .bind(id)
        .execute(&w.pool)
        .await
        .unwrap();
}

async fn unrevoked(w: &World) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM access_grant WHERE delegate_id = $1 AND target_id = $2 AND revoked_at IS NULL",
    )
    .bind(w.alice)
    .bind(w.bob)
    .fetch_one(&w.pool)
    .await
    .unwrap()
}

async fn visible_to(w: &World, delegate: Uuid) -> Vec<String> {
    ag::active_for_delegate(&w.pool, delegate)
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.target_username)
        .collect()
}

#[tokio::test]
async fn create_returns_the_row_with_names_and_a_second_create_exists() {
    let w = world().await;
    let mut new = grant(&w, w.alice, w.bob);
    new.scopes = vec![Scope::UsageRead, Scope::ApprovalsDecide, Scope::UsageRead];
    let row = created(&w, new).await;
    assert_eq!(
        (row.delegate_username.as_str(), row.target_username.as_str()),
        ("alice", "bob")
    );
    assert_eq!(row.granted_by_username, "op");
    assert_eq!(row.scopes, vec!["approvals_decide", "usage_read"]);
    assert!(row.covers(Scope::ApprovalsRead) && !row.covers(Scope::Activity));
    assert!(row.in_force(chrono::Utc::now()));
    assert_eq!(
        ag::create(&w.pool, &grant(&w, w.alice, w.bob))
            .await
            .unwrap(),
        CreateOutcome::Exists
    );
    // The reverse pair is a different grant (D16: mutual pairs are allowed).
    created(&w, grant(&w, w.bob, w.alice)).await;
    assert_eq!(ag::get(&w.pool, row.id).await.unwrap(), Some(row));
}

#[tokio::test]
async fn create_refuses_bad_input_and_unavailable_users() {
    let w = world().await;
    let refused = |o: CreateOutcome| match o {
        CreateOutcome::Refused(r) => r,
        other => panic!("expected Refused, got {other:?}"),
    };
    let mut same = grant(&w, w.alice, w.alice);
    assert_eq!(
        refused(ag::create(&w.pool, &same).await.unwrap()),
        Refusal::SameUser
    );
    same = grant(&w, w.alice, w.bob);
    same.granted_by = w.alice;
    assert_eq!(
        refused(ag::create(&w.pool, &same).await.unwrap()),
        Refusal::GrantorIsDelegate
    );
    let mut none = grant(&w, w.alice, w.bob);
    none.scopes.clear();
    assert_eq!(
        refused(ag::create(&w.pool, &none).await.unwrap()),
        Refusal::NoScopes
    );
    let mut blank = grant(&w, w.alice, w.bob);
    blank.reason = "  ".into();
    assert_eq!(
        refused(ag::create(&w.pool, &blank).await.unwrap()),
        Refusal::EmptyReason
    );
    let ghost = grant(&w, Uuid::new_v4(), w.bob);
    assert_eq!(
        refused(ag::create(&w.pool, &ghost).await.unwrap()),
        Refusal::DelegateUnavailable
    );
    let ghost_target = grant(&w, w.alice, Uuid::new_v4());
    assert_eq!(
        refused(ag::create(&w.pool, &ghost_target).await.unwrap()),
        Refusal::TargetUnavailable
    );

    let disabled = insert_user(&w.pool, "dis", None, "disabled").await;
    assert_eq!(
        refused(
            ag::create(&w.pool, &grant(&w, disabled, w.bob))
                .await
                .unwrap()
        ),
        Refusal::DelegateUnavailable
    );
    assert_eq!(
        refused(
            ag::create(&w.pool, &grant(&w, w.alice, disabled))
                .await
                .unwrap()
        ),
        Refusal::TargetUnavailable
    );
    sqlx::query(r#"UPDATE "user" SET erased_at = now() WHERE id = $1"#)
        .bind(disabled)
        .execute(&w.pool)
        .await
        .unwrap();
    let active_but_erased = insert_user(&w.pool, "gone", None, "active").await;
    sqlx::query(r#"UPDATE "user" SET erased_at = now() WHERE id = $1"#)
        .bind(active_but_erased)
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(
        refused(
            ag::create(&w.pool, &grant(&w, w.alice, active_but_erased))
                .await
                .unwrap()
        ),
        Refusal::TargetUnavailable
    );

    assert!(ag::set_integration(&w.pool, w.alice, true).await.unwrap());
    assert_eq!(
        refused(
            ag::create(&w.pool, &grant(&w, w.alice, w.bob))
                .await
                .unwrap()
        ),
        Refusal::DelegateIsIntegration
    );
    // An integration user may be a target.
    created(&w, grant(&w, w.bob, w.alice)).await;
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM access_grant")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(rows, 1, "refusals wrote nothing");
}

#[tokio::test]
async fn an_expired_grant_does_not_block_a_new_one_and_is_revoked() {
    let w = world().await;
    let mut old = grant(&w, w.alice, w.bob);
    old.expires_at = Some(chrono::Utc::now() + chrono::Duration::hours(1));
    let old = created(&w, old).await;
    assert_eq!(
        ag::create(&w.pool, &grant(&w, w.alice, w.bob))
            .await
            .unwrap(),
        CreateOutcome::Exists
    );
    expire(&w, old.id).await;
    assert!(ag::active_grant(&w.pool, w.alice, w.bob)
        .await
        .unwrap()
        .is_none());
    let new = created(&w, grant(&w, w.alice, w.bob)).await;
    assert_ne!(new.id, old.id);
    let old_now = ag::get(&w.pool, old.id).await.unwrap().unwrap();
    assert!(
        old_now.revoked_at.is_some(),
        "the expired row is closed in the same transaction"
    );
    let by: Option<Uuid> = sqlx::query_scalar("SELECT revoked_by FROM access_grant WHERE id = $1")
        .bind(old.id)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(by, Some(w.op));
    assert_eq!(
        ag::active_grant(&w.pool, w.alice, w.bob)
            .await
            .unwrap()
            .map(|r| r.id),
        Some(new.id)
    );
}

#[tokio::test]
async fn two_concurrent_creates_for_one_pair_make_one_grant() {
    let w = world().await;
    let (a, b) = (grant(&w, w.alice, w.bob), grant(&w, w.alice, w.bob));
    let (ra, rb) = tokio::join!(ag::create(&w.pool, &a), ag::create(&w.pool, &b));
    assert_race_outcome(ra.unwrap(), rb.unwrap());
    assert_eq!(unrevoked(&w).await, 1);
}

#[tokio::test]
async fn two_concurrent_creates_over_an_expired_grant_make_one_grant() {
    let w = world().await;
    let old = created(&w, grant(&w, w.alice, w.bob)).await;
    expire(&w, old.id).await;
    let (a, b) = (grant(&w, w.alice, w.bob), grant(&w, w.alice, w.bob));
    let (ra, rb) = tokio::join!(ag::create(&w.pool, &a), ag::create(&w.pool, &b));
    assert_race_outcome(ra.unwrap(), rb.unwrap());
    assert_eq!(unrevoked(&w).await, 1);
    assert!(ag::get(&w.pool, old.id)
        .await
        .unwrap()
        .unwrap()
        .revoked_at
        .is_some());
}

fn assert_race_outcome(a: CreateOutcome, b: CreateOutcome) {
    let created = |o: &CreateOutcome| matches!(o, CreateOutcome::Created(_));
    assert_eq!(
        (created(&a), created(&b)),
        (!created(&b), !created(&a)),
        "exactly one create wins"
    );
    assert!(
        [&a, &b].iter().any(|o| **o == CreateOutcome::Exists),
        "the loser sees Exists: {a:?} / {b:?}"
    );
}

#[tokio::test]
async fn create_and_revoke_write_their_audit_row_in_the_same_transaction() {
    let w = world().await;
    let audit_rows = || async {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM authz_audit WHERE principal = $1 AND resource = 'admin:access_grants' AND reason LIKE 'access grant %'",
        )
        .bind(w.op)
        .fetch_one(&w.pool)
        .await
        .unwrap()
    };
    let row = created(&w, grant(&w, w.alice, w.bob)).await;
    assert_eq!(audit_rows().await, 1);
    ag::revoke(&w.pool, row.id, w.op).await.unwrap().unwrap();
    assert_eq!(audit_rows().await, 2);
    assert!(ag::revoke(&w.pool, row.id, w.op).await.unwrap().is_none());
    assert_eq!(audit_rows().await, 2, "a no-op revoke writes nothing");
}

#[tokio::test]
async fn revoke_is_once_and_a_new_grant_is_allowed_after() {
    let w = world().await;
    let row = created(&w, grant(&w, w.alice, w.bob)).await;
    assert!(ag::revoke(&w.pool, Uuid::new_v4(), w.op)
        .await
        .unwrap()
        .is_none());
    let revoked = ag::revoke(&w.pool, row.id, w.op).await.unwrap().unwrap();
    assert_eq!(revoked.id, row.id);
    assert!(revoked.revoked_at.is_some() && !revoked.active);
    assert!(
        ag::revoke(&w.pool, row.id, w.op).await.unwrap().is_none(),
        "already revoked"
    );
    assert!(visible_to(&w, w.alice).await.is_empty());
    let again = created(&w, grant(&w, w.alice, w.bob)).await;
    assert_ne!(again.id, row.id);
    // History is kept: both rows list for the target, newest first.
    let mine: Vec<Uuid> = ag::list_for_target(&w.pool, w.bob, None, 1000)
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.id)
        .collect();
    assert_eq!(mine, vec![again.id, row.id]);
}

#[tokio::test]
async fn the_active_rule_has_one_answer_for_each_inactive_cause() {
    let w = world().await;
    assert!(visible_to(&w, w.alice).await.is_empty());
    created(&w, grant(&w, w.alice, w.bob)).await;
    assert_eq!(visible_to(&w, w.alice).await, vec!["bob"]);
    assert!(ag::active_grant(&w.pool, w.alice, w.bob)
        .await
        .unwrap()
        .is_some());
    assert!(
        ag::active_grant(&w.pool, w.bob, w.alice)
            .await
            .unwrap()
            .is_none(),
        "grants are directed"
    );
    assert!(
        ag::active_for_delegate(&w.pool, w.op)
            .await
            .unwrap()
            .is_empty(),
        "the grantor sees nothing by granting"
    );

    // Delegate disabled, then re-enabled.
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(w.alice)
        .execute(&w.pool)
        .await
        .unwrap();
    assert!(visible_to(&w, w.alice).await.is_empty());
    assert!(ag::active_grant(&w.pool, w.alice, w.bob)
        .await
        .unwrap()
        .is_none());
    sqlx::query(r#"UPDATE "user" SET status = 'active' WHERE id = $1"#)
        .bind(w.alice)
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(visible_to(&w, w.alice).await, vec!["bob"]);

    // Delegate flagged as an integration user, then unflagged.
    assert!(ag::set_integration(&w.pool, w.alice, true).await.unwrap());
    assert!(visible_to(&w, w.alice).await.is_empty());
    assert!(ag::active_grant(&w.pool, w.alice, w.bob)
        .await
        .unwrap()
        .is_none());
    assert!(ag::set_integration(&w.pool, w.alice, false).await.unwrap());
    assert_eq!(visible_to(&w, w.alice).await, vec!["bob"]);

    // Expired (set directly in the past; the CHECKs do not constrain it).
    sqlx::query("UPDATE access_grant SET expires_at = now() - interval '1 second'")
        .execute(&w.pool)
        .await
        .unwrap();
    assert!(visible_to(&w, w.alice).await.is_empty());
    sqlx::query("UPDATE access_grant SET expires_at = now() + interval '1 hour'")
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(visible_to(&w, w.alice).await, vec!["bob"]);

    // Target disabled (O4), then re-enabled: the grant stands again.
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(w.bob)
        .execute(&w.pool)
        .await
        .unwrap();
    assert!(visible_to(&w, w.alice).await.is_empty());
    assert!(ag::active_grant(&w.pool, w.alice, w.bob)
        .await
        .unwrap()
        .is_none());
    sqlx::query(r#"UPDATE "user" SET status = 'active' WHERE id = $1"#)
        .bind(w.bob)
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(visible_to(&w, w.alice).await, vec!["bob"]);

    // Target erased.
    sqlx::query(r#"UPDATE "user" SET erased_at = now() WHERE id = $1"#)
        .bind(w.bob)
        .execute(&w.pool)
        .await
        .unwrap();
    assert!(visible_to(&w, w.alice).await.is_empty());
    sqlx::query(r#"UPDATE "user" SET erased_at = NULL WHERE id = $1"#)
        .bind(w.bob)
        .execute(&w.pool)
        .await
        .unwrap();

    // Revoked.
    sqlx::query("UPDATE access_grant SET revoked_at = now(), revoked_by = $1")
        .bind(w.op)
        .execute(&w.pool)
        .await
        .unwrap();
    assert!(visible_to(&w, w.alice).await.is_empty());
}

#[tokio::test]
async fn list_filters_by_side_and_by_active_and_lists_newest_first() {
    let w = world().await;
    let carol = insert_user(&w.pool, "carol", None, "active").await;
    let a = created(&w, grant(&w, w.alice, w.bob)).await;
    let b = created(&w, grant(&w, w.alice, carol)).await;
    let c = created(&w, grant(&w, carol, w.bob)).await;
    ag::revoke(&w.pool, a.id, w.op).await.unwrap();
    let ids = |rows: Vec<GrantRow>| rows.into_iter().map(|r| r.id).collect::<Vec<_>>();
    let all = ids(ag::list_page(&w.pool, ListFilter::default(), None, 1000)
        .await
        .unwrap());
    assert_eq!(all, vec![c.id, b.id, a.id]);
    let by_delegate = ListFilter {
        delegate: Some(w.alice),
        ..Default::default()
    };
    assert_eq!(
        ids(ag::list_page(&w.pool, by_delegate, None, 1000)
            .await
            .unwrap()),
        vec![b.id, a.id]
    );
    let by_target = ListFilter {
        target: Some(w.bob),
        ..Default::default()
    };
    assert_eq!(
        ids(ag::list_page(&w.pool, by_target, None, 1000).await.unwrap()),
        vec![c.id, a.id]
    );
    let active = ListFilter {
        active: Some(true),
        ..Default::default()
    };
    assert_eq!(
        ids(ag::list_page(&w.pool, active, None, 1000).await.unwrap()),
        vec![c.id, b.id]
    );
    let inactive = ListFilter {
        active: Some(false),
        ..Default::default()
    };
    assert_eq!(
        ids(ag::list_page(&w.pool, inactive, None, 1000).await.unwrap()),
        vec![a.id]
    );
    let flags: Vec<bool> = ag::list_for_target(&w.pool, w.bob, None, 1000)
        .await
        .unwrap()
        .iter()
        .map(|r| r.active)
        .collect();
    assert_eq!(flags, vec![true, false]);
    assert_eq!(
        ids(ag::list_for_target(&w.pool, w.bob, None, 1000)
            .await
            .unwrap()),
        vec![c.id, a.id]
    );
    assert!(ag::list_for_target(&w.pool, w.alice, None, 1000)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn the_table_checks_reject_what_the_api_cannot_express() {
    let w = world().await;
    let insert = |delegate: Uuid,
                  target: Uuid,
                  granted_by: Uuid,
                  scopes: Vec<&'static str>,
                  reason: &'static str| {
        let pool = w.pool.clone();
        async move {
            sqlx::query("INSERT INTO access_grant (delegate_id, target_id, scopes, granted_by, reason) VALUES ($1, $2, $3, $4, $5)")
                .bind(delegate)
                .bind(target)
                .bind(scopes)
                .bind(granted_by)
                .bind(reason)
                .execute(&pool)
                .await
        }
    };
    assert!(insert(w.alice, w.bob, w.op, vec!["approvals_read"], "ok")
        .await
        .is_ok());
    sqlx::query("DELETE FROM access_grant")
        .execute(&w.pool)
        .await
        .unwrap();
    assert!(
        insert(w.alice, w.bob, w.op, vec!["root"], "x")
            .await
            .is_err(),
        "unknown scope"
    );
    assert!(
        insert(w.alice, w.bob, w.op, vec!["audit_read", "root"], "x")
            .await
            .is_err(),
        "one unknown scope"
    );
    assert!(
        insert(w.alice, w.bob, w.op, vec![], "x").await.is_err(),
        "empty scopes"
    );
    assert!(
        insert(w.alice, w.bob, w.op, vec!["audit_read"], "")
            .await
            .is_err(),
        "empty reason"
    );
    assert!(
        insert(w.alice, w.alice, w.op, vec!["audit_read"], "x")
            .await
            .is_err(),
        "self grant"
    );
    assert!(
        insert(w.alice, w.bob, w.alice, vec!["audit_read"], "x")
            .await
            .is_err(),
        "grantor is delegate"
    );
    // Two unrevoked rows for one pair are rejected by the partial unique index.
    assert!(insert(w.alice, w.bob, w.op, vec!["audit_read"], "x")
        .await
        .is_ok());
    assert!(insert(w.alice, w.bob, w.op, vec!["activity"], "y")
        .await
        .is_err());
}

#[tokio::test]
async fn erasing_either_side_deletes_the_grants_but_a_grantor_keeps_its_history() {
    let w = world().await;
    let carol = insert_user(&w.pool, "carol", None, "active").await;
    let as_delegate = created(&w, grant(&w, w.alice, w.bob)).await;
    let as_target = created(&w, grant(&w, carol, w.alice)).await;
    let unrelated = created(&w, grant(&w, carol, w.bob)).await;
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(w.alice)
        .execute(&w.pool)
        .await
        .unwrap();
    let c = erase_principal_rows(&w.pool, w.alice, PrincipalId(w.op), "admin")
        .await
        .unwrap();
    assert_eq!(c.access_grants_removed, 2);
    assert!(ag::get(&w.pool, as_delegate.id).await.unwrap().is_none());
    assert!(ag::get(&w.pool, as_target.id).await.unwrap().is_none());
    assert!(ag::get(&w.pool, unrelated.id).await.unwrap().is_some());
    assert_eq!(
        erase_principal_rows(&w.pool, w.alice, PrincipalId(w.op), "admin")
            .await
            .unwrap()
            .access_grants_removed,
        0
    );

    // The operator who granted is erased: the row stays (granted_by is history; the tombstone user row remains).
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(w.op)
        .execute(&w.pool)
        .await
        .unwrap();
    let c = erase_principal_rows(&w.pool, w.op, PrincipalId(w.bob), "admin")
        .await
        .unwrap();
    assert_eq!(c.access_grants_removed, 0);
    let kept = ag::get(&w.pool, unrelated.id).await.unwrap().unwrap();
    assert_eq!(kept.granted_by_username, "op");
}

#[tokio::test]
async fn set_integration_flips_the_flag_and_reports_unknown_users() {
    let w = world().await;
    assert!(!ag::set_integration(&w.pool, Uuid::new_v4(), true)
        .await
        .unwrap());
    let flag = |id: Uuid| {
        let pool = w.pool.clone();
        async move {
            kubeclaw_store::rbac::user_row_by_username(
                &pool,
                if id == w.alice { "alice" } else { "bob" },
            )
            .await
            .unwrap()
            .unwrap()
            .5
        }
    };
    assert!(!flag(w.alice).await);
    assert!(ag::set_integration(&w.pool, w.alice, true).await.unwrap());
    assert!(flag(w.alice).await && !flag(w.bob).await);
    assert!(ag::set_integration(&w.pool, w.alice, false).await.unwrap());
    assert!(!flag(w.alice).await);
    sqlx::query(r#"UPDATE "user" SET erased_at = now() WHERE id = $1"#)
        .bind(w.alice)
        .execute(&w.pool)
        .await
        .unwrap();
    assert!(
        !ag::set_integration(&w.pool, w.alice, true).await.unwrap(),
        "an erased user is left alone"
    );
    sqlx::query(r#"UPDATE "user" SET erased_at = NULL WHERE id = $1"#)
        .bind(w.alice)
        .execute(&w.pool)
        .await
        .unwrap();
    let row = created(&w, grant(&w, w.bob, w.alice)).await;
    ag::set_integration(&w.pool, w.alice, true).await.unwrap();
    assert!(
        ag::get(&w.pool, row.id)
            .await
            .unwrap()
            .unwrap()
            .target_integration
    );
}

#[tokio::test]
async fn decider_grant_holds_only_for_the_live_decide_grant_of_that_pair() {
    let w = world().await;
    let mut new = grant(&w, w.alice, w.bob);
    new.scopes = vec![Scope::ApprovalsDecide];
    let g = created(&w, new).await;
    let holds = |grant: Uuid, d: Uuid, o: Uuid| {
        let pool = w.pool.clone();
        async move { ag::decider_grant_holds(&pool, grant, d, o).await.unwrap() }
    };
    assert!(holds(g.id, w.alice, w.bob).await);
    assert!(!holds(g.id, w.bob, w.alice).await, "another delegate");
    assert!(!holds(g.id, w.alice, w.op).await, "another target");
    assert!(
        !holds(Uuid::new_v4(), w.alice, w.bob).await,
        "another grant id"
    );
    expire(&w, g.id).await;
    assert!(!holds(g.id, w.alice, w.bob).await, "expired");
    let g2 = created(&w, grant(&w, w.alice, w.op)).await;
    assert!(
        !holds(g2.id, w.alice, w.op).await,
        "approvals_read alone does not decide"
    );
    let mut again = grant(&w, w.alice, w.bob);
    again.scopes = vec![Scope::ApprovalsDecide];
    let g3 = created(&w, again).await;
    assert!(holds(g3.id, w.alice, w.bob).await);
    ag::revoke(&w.pool, g3.id, w.op).await.unwrap();
    assert!(!holds(g3.id, w.alice, w.bob).await, "revoked");
}

/// F8 (docs/reviews/2026-12-06-rbac-review-triage.md): the anonymous principal and service principals are neither delegate nor
/// target: refused at creation, and a row of that shape written behind the store's back is never active.
#[tokio::test]
async fn anonymous_and_service_principals_are_refused_and_never_active() {
    let w = world().await;
    let anon = kubeclaw_store::ANONYMOUS_PRINCIPAL;
    let svc = kubeclaw_store::identity::create_service_principal(&w.pool, "mail")
        .await
        .unwrap()
        .id;
    let refused = |new: NewGrant| {
        let pool = w.pool.clone();
        async move { ag::create(&pool, &new).await.unwrap() }
    };
    assert_eq!(
        refused(grant(&w, w.alice, anon)).await,
        CreateOutcome::Refused(Refusal::TargetUnavailable)
    );
    assert_eq!(
        refused(grant(&w, w.alice, svc)).await,
        CreateOutcome::Refused(Refusal::TargetUnavailable)
    );
    assert_eq!(
        refused(grant(&w, anon, w.bob)).await,
        CreateOutcome::Refused(Refusal::DelegateUnavailable)
    );
    assert_eq!(
        refused(grant(&w, svc, w.bob)).await,
        CreateOutcome::Refused(Refusal::DelegateUnavailable)
    );
    // Twin: two human users are accepted.
    created(&w, grant(&w, w.alice, w.bob)).await;
    for (delegate, target) in [(w.alice, anon), (svc, w.bob)] {
        sqlx::query("INSERT INTO access_grant (delegate_id, target_id, scopes, granted_by, reason) VALUES ($1, $2, '{approvals_read}', $3, 'x')")
            .bind(delegate)
            .bind(target)
            .bind(w.op)
            .execute(&w.pool)
            .await
            .unwrap();
        assert!(ag::active_grant(&w.pool, delegate, target)
            .await
            .unwrap()
            .is_none());
    }
    assert_eq!(visible_to(&w, w.alice).await, vec!["bob".to_string()]);
}

fn ids(rows: Vec<GrantRow>) -> Vec<Uuid> {
    rows.into_iter().map(|r| r.id).collect()
}

/// Keyset paging of both grant lists: pages of 3 over 8 rows (one older active grant behind seven newer revoked ones) walk every row
/// once, newest first, with no silent cap; `active` is applied in the query, so a filtered page is still full.
#[tokio::test]
async fn both_grant_lists_walk_every_row_by_keyset_without_a_cap() {
    let w = world().await;
    let active = created(&w, grant(&w, w.alice, w.bob)).await;
    sqlx::query(
        "INSERT INTO access_grant (delegate_id, target_id, scopes, granted_by, reason, created_at, revoked_at, revoked_by) \
         SELECT $1, $2, '{usage_read}', $3, 'churn', now() + make_interval(secs => i), now() + make_interval(secs => i), $3 \
         FROM generate_series(1, 7) AS i",
    )
    .bind(w.op)
    .bind(w.bob)
    .bind(w.alice)
    .execute(&w.pool)
    .await
    .unwrap();
    let everything = ag::list_for_target(&w.pool, w.bob, None, 1000)
        .await
        .unwrap();
    assert_eq!(everything.len(), 8);
    assert_eq!(
        everything.last().unwrap().id,
        active.id,
        "newest first: the old active grant is last"
    );
    for mine in [true, false] {
        let mut seen: Vec<Uuid> = Vec::new();
        let mut after = None;
        loop {
            let page = if mine {
                ag::list_for_target(&w.pool, w.bob, after, 3).await.unwrap()
            } else {
                ag::list_page(&w.pool, ListFilter::default(), after, 3)
                    .await
                    .unwrap()
            };
            seen.extend(page.iter().map(|r| r.id));
            match page.last() {
                Some(l) if page.len() == 3 => after = Some((l.created_at, l.id)),
                _ => break,
            }
        }
        assert_eq!(seen, ids(everything.clone()), "mine={mine}");
    }
    let only_active = ListFilter {
        active: Some(true),
        ..Default::default()
    };
    let page = ag::list_page(&w.pool, only_active, None, 3).await.unwrap();
    assert_eq!(
        ids(page),
        vec![active.id],
        "the filter applies before the limit"
    );
}

#[tokio::test]
async fn rows_with_equal_created_at_are_walked_once_each_in_id_order_across_page_boundaries() {
    let w = world().await;
    sqlx::query(
        "INSERT INTO access_grant (delegate_id, target_id, scopes, granted_by, reason, created_at, revoked_at, revoked_by) \
         SELECT $1, $2, '{usage_read}', $3, 'tie', '2026-01-01T00:00:00Z', '2026-01-02T00:00:00Z', $3 FROM generate_series(1, 7)",
    )
    .bind(w.alice)
    .bind(w.bob)
    .bind(w.op)
    .execute(&w.pool)
    .await
    .unwrap();
    let all = ag::list_page(&w.pool, ListFilter::default(), None, 100)
        .await
        .unwrap();
    assert_eq!(all.len(), 7);
    let expected: Vec<Uuid> = all.iter().map(|r| r.id).collect();
    let mut sorted = expected.clone();
    sorted.sort_unstable_by(|a, b| b.cmp(a));
    assert_eq!(expected, sorted, "equal timestamps order by id, descending");
    for mine in [true, false] {
        let (mut seen, mut after) = (Vec::new(), None);
        loop {
            let page = if mine {
                ag::list_for_target(&w.pool, w.bob, after, 3).await.unwrap()
            } else {
                ag::list_page(&w.pool, ListFilter::default(), after, 3)
                    .await
                    .unwrap()
            };
            seen.extend(page.iter().map(|r| r.id));
            match page.last() {
                Some(l) if page.len() == 3 => after = Some((l.created_at, l.id)),
                _ => break,
            }
        }
        assert_eq!(
            seen, expected,
            "mine={mine}: no row skipped or repeated at a boundary"
        );
    }
}
