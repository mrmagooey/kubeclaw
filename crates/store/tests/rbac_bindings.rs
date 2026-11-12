//! Integration tests for `kubeclaw_store::rbac`'s binding functions (Task
//! 10, A7/A12/A13/A14), plus Task 14's `check`-closure TOCTOU fix on
//! `create_binding`/`delete_binding` (mirroring `delete_role`'s own fix).

use kubeclaw_store::rbac::{
    create_binding, delete_binding, list_bindings, put_role, AdminLockout, AnonymousBindingRefused,
    CreateBindingOutcome, GroupSuperuserRefused, InvalidSubjectKind, Permission, ProtectedRole,
    UnknownSubject,
};
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;

async fn test_pool() -> (PgPool, kubeclaw_test_support::Guard) {
    // Above the default: the concurrent-delete race test below fires two
    // simultaneous `delete_binding` calls and needs both to hold their own
    // real connection at once for the race window to open, not to be
    // serialized by pool exhaustion before either reaches the lock (same
    // reasoning as rbac_roles.rs's concurrent_put_role test).
    kubeclaw_test_support::fresh_db_with(PgPoolOptions::new().max_connections(10)).await
}

async fn seed_user(pool: &PgPool, username: &str) {
    sqlx::query(r#"INSERT INTO "user" (username, status) VALUES ($1, 'active')"#)
        .bind(username)
        .execute(pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn create_binding_round_trips_and_refuses_a_duplicate_triple() {
    let (pool, _c) = test_pool().await;
    put_role(&pool, "role-a", &[]).await.unwrap();
    seed_user(&pool, "bob").await;

    assert_eq!(
        create_binding(&pool, "role-a", "user", "bob", |_| Ok(()))
            .await
            .unwrap(),
        CreateBindingOutcome::Created
    );
    // A7, the property under test: the SAME triple again returns
    // AlreadyExists (mapped to 409 by the admin route), never a second row.
    assert_eq!(
        create_binding(&pool, "role-a", "user", "bob", |_| Ok(()))
            .await
            .unwrap(),
        CreateBindingOutcome::AlreadyExists
    );

    let bindings = list_bindings(&pool, Some("role-a"), None).await.unwrap();
    assert_eq!(bindings.len(), 1);
}

#[tokio::test]
async fn create_binding_reports_an_unknown_user_or_channel_instance_subject() {
    let (pool, _c) = test_pool().await;
    put_role(&pool, "role-b", &[]).await.unwrap();

    let err = create_binding(&pool, "role-b", "user", "no-such-user", |_| Ok(()))
        .await
        .unwrap_err();
    assert!(err.downcast_ref::<UnknownSubject>().is_some());

    let err2 = create_binding(
        &pool,
        "role-b",
        "channel_instance",
        "no-such-instance",
        |_| Ok(()),
    )
    .await
    .unwrap_err();
    assert!(err2.downcast_ref::<UnknownSubject>().is_some());
}

/// A7: a group subject is upserted by name -- binding to an IdP group
/// that has never logged in still works, and it is reachable afterward.
#[tokio::test]
async fn create_binding_upserts_an_unknown_group_by_name() {
    let (pool, _c) = test_pool().await;
    put_role(&pool, "role-c", &[]).await.unwrap();

    assert_eq!(
        create_binding(
            &pool,
            "role-c",
            "group",
            "never-logged-in-group",
            |_| Ok(())
        )
        .await
        .unwrap(),
        CreateBindingOutcome::Created
    );
    let group_id: uuid::Uuid =
        sqlx::query_scalar(r#"SELECT id FROM "group" WHERE name = 'never-logged-in-group'"#)
            .fetch_one(&pool)
            .await
            .unwrap();
    let bindings = list_bindings(&pool, Some("role-c"), Some(&group_id.to_string()))
        .await
        .unwrap();
    assert_eq!(bindings.len(), 1);
}

/// A13, the security property under test. Positive control: binding to an
/// ordinary user succeeds.
///
/// (m1) Mutation that must make this test fail: remove the
/// `user_id == crate::ANONYMOUS_PRINCIPAL` check from `create_binding`'s
/// `"user"` arm. With that check removed, the final `assert!(...).is_err()`
/// line below fails: `create_binding(&pool, "role-d", "user", "anonymous", |_| Ok(()))`
/// returns `Ok(CreateBindingOutcome::Created)` instead of an error, so
/// `.unwrap_err()` panics with
/// `called \`Result::unwrap_err()\` on an \`Ok\` value: Created`.
#[tokio::test]
async fn binding_to_anonymous_is_refused_but_an_ordinary_user_is_not() {
    let (pool, _c) = test_pool().await;
    put_role(&pool, "role-d", &[]).await.unwrap();
    seed_user(&pool, "carol").await;

    assert!(create_binding(&pool, "role-d", "user", "carol", |_| Ok(()))
        .await
        .is_ok());

    let err = create_binding(&pool, "role-d", "user", "anonymous", |_| Ok(()))
        .await
        .unwrap_err();
    assert!(err.downcast_ref::<AnonymousBindingRefused>().is_some());
}

/// A12(a), the security property under test: `create_binding` refuses
/// binding a role that already carries the SUPERUSER grant to a group.
/// Positive control: a non-superuser role binds to a group fine.
///
/// (m2) Mutation that must make this test fail: drop the
/// `is_superuser_role` check (and its `if is_superuser_role { return
/// Err(...) }`) from `create_binding`'s `subject_kind == "group"` branch.
/// With that check removed, the final `let err = ...unwrap_err()` line
/// panics: `create_binding(&pool, "superuser-role", "group",
/// "another-group", |_| Ok(()))` returns `Ok(CreateBindingOutcome::Created)`, so
/// `.unwrap_err()` panics with
/// `called \`Result::unwrap_err()\` on an \`Ok\` value: Created`.
#[tokio::test]
async fn binding_a_superuser_role_to_a_group_is_refused_but_an_ordinary_role_is_not() {
    let (pool, _c) = test_pool().await;
    put_role(
        &pool,
        "ordinary-role",
        &[Permission {
            verb: "invoke".into(),
            resource: "tool:x".into(),
        }],
    )
    .await
    .unwrap();
    assert!(
        create_binding(&pool, "ordinary-role", "group", "some-group", |_| Ok(()))
            .await
            .is_ok()
    );

    put_role(
        &pool,
        "superuser-role",
        &[Permission {
            verb: "admin".into(),
            resource: "admin:*".into(),
        }],
    )
    .await
    .unwrap();
    let err = create_binding(
        &pool,
        "superuser-role",
        "group",
        "another-group",
        |_| Ok(()),
    )
    .await
    .unwrap_err();
    assert!(err.downcast_ref::<GroupSuperuserRefused>().is_some());
}

/// A12(b), the controller ruling NOT in the brief: A12 must hold from the
/// OTHER direction too. A role that already has a group binding must
/// refuse a `put_role` that would add the SUPERUSER grant to it --
/// otherwise an operator could reach the exact state A12(a) forbids just by
/// sequencing the two calls the other way round (bind to a group first,
/// escalate the role's permissions second).
///
/// Positive control: the identical `put_role` sequence succeeds when the
/// role has only a USER binding (never a group one) -- proves the refusal
/// is keyed on the group binding, not merely on "this role already
/// existed" or "this role is being escalated to SUPERUSER".
///
/// (m3) Mutation that must make this test fail: remove the
/// `sets_superuser` / `has_group_binding` check block from `put_role`
/// (the one added directly before the `DELETE FROM role_permission`
/// write). With that block removed, the
/// `let err = put_role(&pool, "group-bound-role", &[SUPERUSER]).await
/// .unwrap_err();` line panics: the call instead returns
/// `Ok(RolePutOutcome::Updated { .. })`, so `.unwrap_err()` panics with
/// `called \`Result::unwrap_err()\` on an \`Ok\` value: Updated { .. }`.
#[tokio::test]
async fn put_role_refuses_adding_the_superuser_grant_to_a_role_with_an_existing_group_binding() {
    let (pool, _c) = test_pool().await;

    // Positive control: a role with only a USER binding may freely be
    // escalated to SUPERUSER by put_role.
    put_role(&pool, "user-bound-role", &[]).await.unwrap();
    seed_user(&pool, "erin").await;
    assert_eq!(
        create_binding(&pool, "user-bound-role", "user", "erin", |_| Ok(()))
            .await
            .unwrap(),
        CreateBindingOutcome::Created
    );
    let ok = put_role(
        &pool,
        "user-bound-role",
        &[Permission {
            verb: "admin".into(),
            resource: "admin:*".into(),
        }],
    )
    .await;
    assert!(
        ok.is_ok(),
        "a role with only a user binding must be freely escalatable to SUPERUSER, got: {ok:?}"
    );

    // The property under test: the same sequence, but with a GROUP binding
    // instead, must refuse the escalating put_role.
    put_role(&pool, "group-bound-role", &[]).await.unwrap();
    assert_eq!(
        create_binding(&pool, "group-bound-role", "group", "some-group", |_| Ok(()))
            .await
            .unwrap(),
        CreateBindingOutcome::Created
    );
    let err = put_role(
        &pool,
        "group-bound-role",
        &[Permission {
            verb: "admin".into(),
            resource: "admin:*".into(),
        }],
    )
    .await
    .unwrap_err();
    assert!(
        err.downcast_ref::<GroupSuperuserRefused>().is_some(),
        "put_role must refuse adding SUPERUSER to a role with an existing group binding, got: {err}"
    );
}

/// A6, the security property under test: `create_binding` refuses a
/// `schedule-invoke-*` role the same as `put_role`/`delete_role` do.
///
/// (m6) Mutation that must make this test fail: remove the
/// `is_protected_role_name(role_name)` check from the top of
/// `create_binding`. With that check removed, the `let err = ...
/// unwrap_err()` line panics: `create_binding(&pool,
/// "schedule-invoke-abc-tool", "user", "dave", |_| Ok(()))` returns
/// `Ok(CreateBindingOutcome::Created)` (the role does not even need to
/// exist first for THIS particular test to observe a change -- without the
/// check it would instead fail with `UnknownRole`, still not
/// `ProtectedRole`), so `.unwrap_err().downcast_ref::<ProtectedRole>()` is
/// `None` and the final `assert!` panics.
#[tokio::test]
async fn create_binding_refuses_a_schedule_invoke_role_the_same_as_a_role_put() {
    let (pool, _c) = test_pool().await;
    seed_user(&pool, "dave").await;
    let err = create_binding(
        &pool,
        "schedule-invoke-abc-tool",
        "user",
        "dave",
        |_| Ok(()),
    )
    .await
    .unwrap_err();
    assert!(err.downcast_ref::<ProtectedRole>().is_some());
}

/// Fix round 1, the security property under test: `admin` is NOT refused
/// outright by `create_binding`'s protected-role check -- only
/// `schedule-invoke-*` is (A6 refuses `admin` for `PUT`/`DELETE` of the
/// role itself, never for binding a user to it). Without this carve-out
/// A14's lockout model is a one-way ratchet: an operator could delete down
/// to the last direct admin user but never top the role back up.
///
/// A `schedule-invoke-*` role must still be refused (unchanged from
/// before this fix), and binding `admin` to a GROUP must still be refused
/// via A12(a) -- the `admin` role holds `admin:*` by construction, so the
/// existing superuser-role check catches it regardless of the protected-
/// name carve-out.
///
/// Mutation that must make this test fail: revert
/// `is_protected_role_name(role_name) && role_name != "admin"` back to
/// plain `is_protected_role_name(role_name)`.
#[tokio::test]
async fn create_binding_allows_binding_admin_to_a_user_but_still_refuses_a_group_or_a_schedule_role(
) {
    let (pool, _c) = test_pool().await;
    // Seed 'admin' directly, the way the lockout tests do -- put_role
    // itself refuses to write it.
    let role_id: uuid::Uuid =
        sqlx::query_scalar("INSERT INTO role (name) VALUES ('admin') RETURNING id")
            .fetch_one(&pool)
            .await
            .unwrap();
    sqlx::query(
        "INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, 'admin', 'admin:*')",
    )
    .bind(role_id)
    .execute(&pool)
    .await
    .unwrap();
    seed_user(&pool, "grace").await;

    // The property under test: binding an ordinary user to `admin` must
    // succeed, not be refused as a protected role.
    assert_eq!(
        create_binding(&pool, "admin", "user", "grace", |_| Ok(())).await.unwrap(),
        CreateBindingOutcome::Created,
        "binding a user to admin must succeed -- A6 only protects admin's own PUT/DELETE, not binding a user to it"
    );

    // Binding admin to a GROUP is still refused, via A12(a) (admin holds
    // admin:*), unaffected by the protected-name carve-out.
    let group_err = create_binding(&pool, "admin", "group", "some-admin-group", |_| Ok(()))
        .await
        .unwrap_err();
    assert!(
        group_err.downcast_ref::<GroupSuperuserRefused>().is_some(),
        "binding admin to a group must still be refused via A12(a), got: {group_err}"
    );

    // A schedule-invoke-* role is still refused outright, unchanged.
    let schedule_err = create_binding(&pool, "schedule-invoke-x-tool", "user", "grace", |_| Ok(()))
        .await
        .unwrap_err();
    assert!(schedule_err.downcast_ref::<ProtectedRole>().is_some());
}

/// D4 U4, the security property under test: unlike `admin`, binding
/// `unverified-ceiling` is refused for EVERY subject kind, with no
/// exemption -- proving the `role_name != "admin"` carve-out in
/// `create_binding` does not accidentally cover it too. Positive
/// control: an ordinary role still binds fine to the same user.
///
/// Mutation that must make this test fail: change
/// `is_bind_or_delete_protected_role_name(role_name) && role_name !=
/// "admin"` to also exempt `"unverified-ceiling"` (e.g. `&& role_name !=
/// "admin" && role_name != "unverified-ceiling"`).
#[tokio::test]
async fn create_binding_refuses_unverified_ceiling_for_every_subject_kind_with_no_exemption() {
    let (pool, _c) = test_pool().await;
    seed_user(&pool, "judy").await;

    let err = create_binding(&pool, "unverified-ceiling", "user", "judy", |_| Ok(()))
        .await
        .unwrap_err();
    assert!(err.downcast_ref::<ProtectedRole>().is_some());

    let group_err = create_binding(&pool, "unverified-ceiling", "group", "some-group", |_| {
        Ok(())
    })
    .await
    .unwrap_err();
    assert!(group_err.downcast_ref::<ProtectedRole>().is_some());

    // Positive control: an ordinary role, same user, binds fine.
    put_role(
        &pool,
        "ordinary-role",
        &[Permission {
            verb: "invoke".to_string(),
            resource: "tool:x".to_string(),
        }],
    )
    .await
    .unwrap();
    let ok = create_binding(&pool, "ordinary-role", "user", "judy", |_| Ok(()))
        .await
        .unwrap();
    assert!(matches!(ok, CreateBindingOutcome::Created));
}

/// A6, the same refusal on the UNBIND side: `delete_binding` also refuses a
/// `schedule-invoke-*` role. Positive control: deleting an ordinary
/// existing binding succeeds.
#[tokio::test]
async fn delete_binding_refuses_a_schedule_invoke_role() {
    let (pool, _c) = test_pool().await;
    put_role(&pool, "role-e", &[]).await.unwrap();
    seed_user(&pool, "frank").await;
    assert_eq!(
        create_binding(&pool, "role-e", "user", "frank", |_| Ok(()))
            .await
            .unwrap(),
        CreateBindingOutcome::Created
    );
    assert!(delete_binding(&pool, "role-e", "user", "frank", |_| Ok(()))
        .await
        .unwrap());

    let err = delete_binding(&pool, "schedule-invoke-abc-tool", "user", "frank", |_| {
        Ok(())
    })
    .await
    .unwrap_err();
    assert!(err.downcast_ref::<ProtectedRole>().is_some());
}

/// C1 (review follow-up): unlike `create_binding`, `delete_binding` had no
/// `subject_kind` guard at all -- an unrecognized kind fell through the
/// resolution `match` to `subject_id = None` and returned `Ok(false)`,
/// indistinguishable from "no such binding". It must instead refuse with
/// `InvalidSubjectKind`, the same as `create_binding`. Positive control: a
/// VALID subject_kind with no matching binding still returns `Ok(false)` --
/// the new guard must reject only bad kinds, not every delete.
#[tokio::test]
async fn delete_binding_rejects_an_invalid_subject_kind_but_still_returns_ok_false_for_a_valid_one_with_no_binding(
) {
    let (pool, _c) = test_pool().await;
    put_role(&pool, "role-kind-check", &[]).await.unwrap();

    let err = delete_binding(&pool, "role-kind-check", "robot", "whatever", |_| Ok(()))
        .await
        .unwrap_err();
    assert!(
        err.downcast_ref::<InvalidSubjectKind>().is_some(),
        "an unrecognized subject_kind must be refused with InvalidSubjectKind, not fall through \
         to Ok(false): {err:?}"
    );

    let found = delete_binding(&pool, "role-kind-check", "user", "nobody-here", |_| Ok(()))
        .await
        .unwrap();
    assert!(
        !found,
        "a VALID subject_kind with no matching binding must still return Ok(false)"
    );
}

/// A14, the security property under test: deleting the SECOND-to-last
/// direct-user admin binding is fine; deleting the LAST one is refused.
/// Positive control is the first delete succeeding.
///
/// (m4) Mutation that must make this test fail: drop the
/// `if remaining_after == 0 { return Err(AdminLockout.into()); }` guard
/// from `delete_binding`. With that guard removed, the
/// `let err = delete_binding(&pool, "admin", "user",
/// "admin-two", |_| Ok(())).await.unwrap_err();` line panics: the call instead returns
/// `Ok(true)`, so `.unwrap_err()` panics with
/// `called \`Result::unwrap_err()\` on an \`Ok\` value: true`.
#[tokio::test]
async fn admin_lockout_refuses_deleting_the_last_direct_user_binding_to_admin() {
    let (pool, _c) = test_pool().await;
    // 'admin' is protected -- put_role itself refuses it; seed it directly.
    let role_id: uuid::Uuid =
        sqlx::query_scalar("INSERT INTO role (name) VALUES ('admin') RETURNING id")
            .fetch_one(&pool)
            .await
            .unwrap();
    seed_user(&pool, "admin-one").await;
    seed_user(&pool, "admin-two").await;
    let u1: uuid::Uuid =
        sqlx::query_scalar(r#"SELECT id FROM "user" WHERE username = 'admin-one'"#)
            .fetch_one(&pool)
            .await
            .unwrap();
    let u2: uuid::Uuid =
        sqlx::query_scalar(r#"SELECT id FROM "user" WHERE username = 'admin-two'"#)
            .fetch_one(&pool)
            .await
            .unwrap();
    for u in [u1, u2] {
        sqlx::query(
            "INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, 'user', $2)",
        )
        .bind(role_id)
        .bind(u.to_string())
        .execute(&pool)
        .await
        .unwrap();
    }

    assert!(
        delete_binding(&pool, "admin", "user", "admin-one", |_| Ok(()))
            .await
            .unwrap(),
        "deleting the second-to-last direct admin binding must succeed"
    );

    let err = delete_binding(&pool, "admin", "user", "admin-two", |_| Ok(()))
        .await
        .unwrap_err();
    assert!(err.downcast_ref::<AdminLockout>().is_some());
}

/// The property under test: a GROUP binding to `admin` never counts
/// toward the lockout guard, even if it is the only OTHER binding left --
/// deleting the sole direct-user binding must still be refused.
///
/// (m5) Mutation that must make this test fail: change the guard's COUNT
/// query in `delete_binding` from
/// `WHERE role_id = $1 AND subject_kind = 'user' AND subject_id != $2` to
/// also count `subject_kind = 'group'` (e.g. drop the `subject_kind =
/// 'user'` clause entirely). With that change, `remaining_after` counts the
/// surviving group binding as 1, so the guard's `remaining_after == 0`
/// check is false and `delete_binding(&pool, "admin", "user",
/// "sole-admin", |_| Ok(()))` returns `Ok(true)` instead of erroring; the
/// `let err = ...unwrap_err()` line then panics with
/// `called \`Result::unwrap_err()\` on an \`Ok\` value: true`.
#[tokio::test]
async fn a_group_binding_to_admin_never_prevents_the_lockout_guard_from_firing() {
    let (pool, _c) = test_pool().await;
    let role_id: uuid::Uuid =
        sqlx::query_scalar("INSERT INTO role (name) VALUES ('admin') RETURNING id")
            .fetch_one(&pool)
            .await
            .unwrap();
    seed_user(&pool, "sole-admin").await;
    let user_id: uuid::Uuid =
        sqlx::query_scalar(r#"SELECT id FROM "user" WHERE username = 'sole-admin'"#)
            .fetch_one(&pool)
            .await
            .unwrap();
    let group_id: uuid::Uuid =
        sqlx::query_scalar(r#"INSERT INTO "group" (name) VALUES ('some-admins') RETURNING id"#)
            .fetch_one(&pool)
            .await
            .unwrap();
    sqlx::query(
        "INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, 'user', $2)",
    )
    .bind(role_id)
    .bind(user_id.to_string())
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, 'group', $2)",
    )
    .bind(role_id)
    .bind(group_id.to_string())
    .execute(&pool)
    .await
    .unwrap();

    let err = delete_binding(&pool, "admin", "user", "sole-admin", |_| Ok(()))
        .await
        .unwrap_err();
    assert!(err.downcast_ref::<AdminLockout>().is_some());
}

/// Concurrency (A14 must be race-free), rewritten deterministic (fix round
/// 2): the previous version fired two concurrent `delete_binding` calls
/// against two remaining admin bindings and asserted on the pair's
/// outcome, but that shape is VACUOUS -- with the `role:admin` advisory
/// lock removed from `delete_binding` entirely, both calls still happened
/// to interleave (on this scheduler) in an order that left one binding
/// behind, so the test passed even with the lock deleted.
///
/// This version proves the lock is actually taken and actually blocks a
/// second caller, instead of inferring it from a race's outcome:
/// connection A opens its own transaction and takes the literal
/// `role:admin` advisory lock itself (the exact key `delete_binding`
/// takes for role `admin`). A `delete_binding` call is then spawned on the
/// shared pool and polled against `pg_locks` -- bounded by a deadline,
/// never a bare sleep -- for a NOT-granted advisory-lock row: direct proof
/// the spawned call is blocked waiting on an advisory lock, not merely
/// slow for some unrelated reason. Only once that is observed does
/// connection A commit (releasing the lock), and the spawned delete is
/// asserted to then complete successfully.
///
/// The lockout invariant itself is proven immediately after this,
/// sequentially -- no concurrency needed for this half, it is the same
/// property `admin_lockout_refuses_deleting_the_last_direct_user_binding_
/// to_admin` already covers, repeated here so this test is a single
/// self-contained proof of both halves of A14 (the lock exists AND the
/// count it protects is right): with two direct-user admin bindings left,
/// the first delete succeeds and the second is refused with
/// `AdminLockout`.
///
/// Mutation that must make the BLOCKED assertion fail: remove the
/// `pg_advisory_xact_lock` call from `delete_binding`'s `role_name ==
/// "admin"` branch -- the spawned delete then never requests any advisory
/// lock at all, so `pg_locks` never shows a not-granted row and the poll
/// runs out its deadline with `blocked` still `false`.
#[tokio::test]
async fn delete_binding_blocks_on_the_role_admin_lock_then_the_lockout_invariant_holds() {
    let (pool, _c) = test_pool().await;
    let role_id: uuid::Uuid =
        sqlx::query_scalar("INSERT INTO role (name) VALUES ('admin') RETURNING id")
            .fetch_one(&pool)
            .await
            .unwrap();
    seed_user(&pool, "lock-admin-one").await;
    seed_user(&pool, "lock-admin-two").await;
    seed_user(&pool, "lock-admin-three").await;
    for username in ["lock-admin-one", "lock-admin-two", "lock-admin-three"] {
        let user_id: uuid::Uuid =
            sqlx::query_scalar(r#"SELECT id FROM "user" WHERE username = $1"#)
                .bind(username)
                .fetch_one(&pool)
                .await
                .unwrap();
        sqlx::query(
            "INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, 'user', $2)",
        )
        .bind(role_id)
        .bind(user_id.to_string())
        .execute(&pool)
        .await
        .unwrap();
    }

    // Connection A: hold the exact role:admin advisory lock delete_binding
    // takes, on its own transaction, without committing.
    let mut lock_tx = pool.begin().await.expect("begin lock-holding tx");
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind("role:admin")
        .execute(&mut *lock_tx)
        .await
        .expect("acquire the role:admin advisory lock");

    let pool2 = pool.clone();
    let handle = tokio::spawn(async move {
        delete_binding(&pool2, "admin", "user", "lock-admin-one", |_| Ok(())).await
    });

    // Poll pg_locks for a NOT-granted advisory-lock row -- direct proof the
    // spawned delete is blocked waiting on an advisory lock, not just slow.
    // Bounded deadline, never a bare sleep.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let mut blocked = false;
    while std::time::Instant::now() < deadline {
        let waiting: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE locktype = 'advisory' AND NOT granted AND database = (SELECT oid FROM pg_database WHERE datname = current_database()))",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        if waiting {
            blocked = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(
        blocked,
        "delete_binding(\"admin\", ..., |_| Ok(())) must be observed blocked in pg_locks waiting on the \
         role:admin advisory lock while connection A still holds it"
    );

    // Release the lock; the spawned delete must now proceed and succeed.
    lock_tx
        .commit()
        .await
        .expect("release the role:admin advisory lock");
    let result: anyhow::Result<bool> =
        tokio::time::timeout(std::time::Duration::from_secs(5), handle)
            .await
            .expect("delete_binding must complete shortly after the lock is released")
            .expect("task must not panic");
    assert!(
        result.unwrap(),
        "delete_binding must succeed once the lock is free (two OTHER direct user bindings remain)"
    );

    // The lockout invariant itself, sequential: two direct-user admin
    // bindings remain (lock-admin-two, lock-admin-three). The first
    // delete succeeds; the second is refused with AdminLockout.
    assert!(
        delete_binding(&pool, "admin", "user", "lock-admin-two", |_| Ok(()))
            .await
            .unwrap(),
        "deleting the second-to-last direct admin binding must succeed"
    );
    let err = delete_binding(&pool, "admin", "user", "lock-admin-three", |_| Ok(()))
        .await
        .unwrap_err();
    assert!(err.downcast_ref::<AdminLockout>().is_some());
}

/// Task 14's TOCTOU fix under direct test (the `create_binding` half;
/// `delete_role_checks_the_permissions_as_of_the_lock_not_a_stale_read` in
/// `rbac_roles.rs` is the model this is copied from): `create_binding`'s
/// `check` closure must see the permission set AS OF the `role:<role_name>`
/// lock, not a caller-side read taken beforehand. Connection A holds the
/// lock and widens the role's permissions (without committing) while a
/// spawned `create_binding` is observed blocked in `pg_locks`; only once
/// connection A commits does the spawned call proceed, and its `check`
/// closure must then observe the WIDENED set, recorded here via a shared
/// cell. Mutation that must make this fail: move the `check(&permissions)?`
/// call in `create_binding` to BEFORE the `pg_advisory_xact_lock` line (or
/// have the caller read the role separately and pass a closure over that
/// stale read instead) -- either way `check` would then see the
/// pre-widen permission set.
#[tokio::test]
async fn create_binding_checks_the_permissions_as_of_the_lock_not_a_stale_read() {
    let (pool, _c) = test_pool().await;
    put_role(
        &pool,
        "toctou-bind-role",
        &[Permission {
            verb: "invoke".into(),
            resource: "tool:x".into(),
        }],
    )
    .await
    .unwrap();
    let role_id: uuid::Uuid =
        sqlx::query_scalar("SELECT id FROM role WHERE name = 'toctou-bind-role'")
            .fetch_one(&pool)
            .await
            .unwrap();
    seed_user(&pool, "toctou-bind-target").await;

    // Connection A: hold the exact role:toctou-bind-role advisory lock
    // create_binding takes, on its own transaction, and widen the role's
    // permissions inside that same (uncommitted) transaction.
    let mut lock_tx = pool.begin().await.expect("begin lock-holding tx");
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind("role:toctou-bind-role")
        .execute(&mut *lock_tx)
        .await
        .expect("acquire the role:toctou-bind-role advisory lock");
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
        create_binding(
            &pool2,
            "toctou-bind-role",
            "user",
            "toctou-bind-target",
            move |permissions| {
                *seen2.lock().unwrap() = Some(permissions.to_vec());
                Ok(())
            },
        )
        .await
    });

    // Poll pg_locks for a NOT-granted advisory-lock row -- direct proof the
    // spawned create is blocked waiting on an advisory lock, not just slow.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let mut blocked = false;
    while std::time::Instant::now() < deadline {
        let waiting: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE locktype = 'advisory' AND NOT granted AND database = (SELECT oid FROM pg_database WHERE datname = current_database()))",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        if waiting {
            blocked = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(
        blocked,
        "create_binding(\"toctou-bind-role\", ...) must be observed blocked in pg_locks waiting \
         on the role:toctou-bind-role advisory lock while connection A still holds it"
    );

    // Commit the widening and release the lock; the spawned create must
    // now proceed, load the WIDENED permissions under its own lock
    // acquisition, and pass them to `check`.
    lock_tx
        .commit()
        .await
        .expect("commit the widened permissions and release the lock");
    let result: anyhow::Result<CreateBindingOutcome> =
        tokio::time::timeout(std::time::Duration::from_secs(5), handle)
            .await
            .expect("create_binding must complete shortly after the lock is released")
            .expect("task must not panic");
    assert_eq!(
        result.unwrap(),
        CreateBindingOutcome::Created,
        "create_binding must succeed once the lock is free"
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
        "create_binding's check closure must see the WIDENED permission set (the one committed \
         under the lock), not a stale pre-widen read: {observed:?}"
    );
}

#[tokio::test]
async fn bind_and_delete_of_attested_ceiling_are_refused_for_every_subject_kind_and_put_is_allowed()
{
    let (pool, _c) = test_pool().await;
    seed_user(&pool, "kira").await;
    for (kind, subject) in [
        ("user", "kira"),
        ("group", "some-group"),
        ("channel_instance", "dev-x"),
    ] {
        let err = create_binding(&pool, "attested-ceiling", kind, subject, |_| Ok(()))
            .await
            .unwrap_err();
        assert!(
            err.downcast_ref::<ProtectedRole>().is_some(),
            "bind to {kind} must be refused"
        );
    }
    let del = delete_binding(&pool, "attested-ceiling", "user", "kira", |_| Ok(()))
        .await
        .unwrap_err();
    assert!(del.downcast_ref::<ProtectedRole>().is_some());
    // PUT is allowed (that is how an operator widens it) and positive control: an ordinary role binds fine.
    put_role(
        &pool,
        "attested-ceiling",
        &[Permission {
            verb: "invoke".into(),
            resource: "tool:x".into(),
        }],
    )
    .await
    .expect("PUT attested-ceiling must be allowed");
    put_role(&pool, "ordinary-role", &[]).await.unwrap();
    assert!(matches!(
        create_binding(&pool, "ordinary-role", "user", "kira", |_| Ok(()))
            .await
            .unwrap(),
        CreateBindingOutcome::Created
    ));
}
