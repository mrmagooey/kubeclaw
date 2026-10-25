//! Integration tests for `kubeclaw_store::rbac`'s role functions (Task 9,
//! A5/A6).

use kubeclaw_store::rbac::{
    delete_role, get_role, is_bind_or_delete_protected_role_name, is_protected_role_name,
    list_roles, put_role, safe_tool_name, valid_resource_string, valid_role_name, valid_verb,
    InvalidPermission, InvalidRoleName, Permission, ProtectedRole, Role, RolePutOutcome,
};
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;

async fn test_pool() -> (PgPool, kubeclaw_test_support::Guard) {
    // max_connections above the default: the concurrent-put race test below
    // fires ~20 simultaneous put_role calls and needs enough real
    // connections in flight for the race window to actually open, not to be
    // serialized by pool exhaustion before it ever reaches the lock (same
    // reasoning as registry.rs's concurrent_put_tool test).
    kubeclaw_test_support::fresh_db_with(PgPoolOptions::new().max_connections(25)).await
}

/// e2e definition-of-done follow-up: the NAME half accepts `[a-z0-9_-]+`
/// (or exactly `*`) -- real resource names are hyphenated (channel_instance
/// ids, catalog credential ids, and schedule UUIDs), and the original
/// charset (no `-`) rejected all three, meaning none of them could ever be
/// granted through the API. The KIND half is unchanged: still
/// `[a-z0-9_]+`, no hyphen.
#[test]
fn valid_resource_string_accepts_kind_name_and_kind_star_and_rejects_malformed_shapes() {
    // Accepted: a hyphenated name in each of the three real shapes the e2e
    // suite found could never be granted, plus the existing plain-name and
    // wildcard-name cases.
    assert!(valid_resource_string("channel:slack-prod"));
    assert!(valid_resource_string("credential:echo-passthrough"));
    assert!(valid_resource_string(
        "schedule:3fa85f64-5717-4562-b3fc-2c963f66afa6"
    ));
    assert!(valid_resource_string("tool:x"));
    assert!(valid_resource_string("tool:*"));
    // Gate-4 fix: every coordinator built-in tool is namespaced
    // `kubeclaw/<name>` (`tool:kubeclaw/read_message`,
    // `tool:kubeclaw/schedule_turn` -- crates/coordinator/src), and that
    // resource string is already granted directly in crates/coordinator/
    // tests/{read_message,turn_loop}.rs. A `PUT /admin/roles` that reads
    // back a role already holding it (registry_authz_dod.rs's DoD,
    // unverified_ceiling.rs) must not reject re-submitting the same
    // desired state -- `/` is now part of the name charset, but only as a
    // single namespace separator (see the rejected shapes below).
    assert!(valid_resource_string("tool:kubeclaw/read_message"));

    // Rejected: empty name, empty kind, uppercase in the name, whitespace
    // in the name, a wildcard KIND (only the name may be `*`), no colon at
    // all, and a second colon (the "a:b" tail lands in the name half,
    // which contains `:` and so fails both `name == "*"` and the name
    // charset).
    assert!(!valid_resource_string("tool:"));
    assert!(!valid_resource_string(":x"));
    assert!(!valid_resource_string("tool:X"));
    assert!(!valid_resource_string("tool:a b"));
    assert!(!valid_resource_string("*:*"));
    assert!(!valid_resource_string("tool"));
    assert!(!valid_resource_string("tool:a:b"));

    // Regression coverage retained from before this fix: uppercase kind.
    assert!(!valid_resource_string("Tool:x"));

    // Gate-4 fix, continued: `tool:x/y` (a single internal slash) is now
    // VALID -- the assertion this used to be (`!valid_resource_string(
    // "tool:x/y")`) is exactly the bug (see the module doc comment on the
    // positive assertion above). But `/` is only a single namespace
    // separator, not a general path character: a leading/trailing slash
    // or a doubled slash is not a shape any real caller produces, and
    // must stay rejected.
    assert!(valid_resource_string("tool:x/y"));
    assert!(!valid_resource_string("tool:/y"));
    assert!(!valid_resource_string("tool:x/"));
    assert!(!valid_resource_string("tool:x//y"));
}

#[test]
fn valid_verb_accepts_exactly_the_three_known_verbs() {
    assert!(valid_verb("invoke"));
    assert!(valid_verb("read"));
    assert!(valid_verb("admin"));
    assert!(!valid_verb("write"));
    assert!(!valid_verb(""));
}

#[test]
fn valid_role_name_accepts_lowercase_alnum_dash_underscore_up_to_64_chars_and_rejects_everything_else(
) {
    assert!(valid_role_name("dod-user"));
    assert!(valid_role_name("a_b"));
    assert!(valid_role_name(&"a".repeat(64)));
    assert!(!valid_role_name("Dod-User"));
    assert!(!valid_role_name("dod user"));
    assert!(!valid_role_name("dod-user\n"));
    assert!(!valid_role_name(""));
    assert!(!valid_role_name(&"a".repeat(65)));
}

/// Positive control (an ordinary name) plus the property under test.
/// Mutation that must make this fail: drop the `starts_with` disjunct.
#[test]
fn is_protected_role_name_flags_admin_and_every_schedule_invoke_role() {
    assert!(!is_protected_role_name("dod-user"));
    assert!(is_protected_role_name("admin"));
    assert!(is_protected_role_name("schedule-invoke-abc123-tool"));
}

/// D4 U4: `unverified-ceiling` is protected from DELETE/bind but NOT
/// from PUT -- the split the round-2 coherence review's nit called for.
/// Mutation that must make this fail: fold `is_bind_or_delete_protected_
/// role_name`'s extra `|| name == "unverified-ceiling"` disjunct
/// directly into `is_protected_role_name` instead (which would also
/// block PUT).
#[test]
fn unverified_ceiling_is_delete_and_bind_protected_but_not_put_protected() {
    assert!(!is_protected_role_name("unverified-ceiling"));
    assert!(is_bind_or_delete_protected_role_name("unverified-ceiling"));
    // Positive controls: admin/schedule-invoke-* are protected by BOTH.
    assert!(is_protected_role_name("admin"));
    assert!(is_bind_or_delete_protected_role_name("admin"));
    assert!(is_protected_role_name("schedule-invoke-abc-tool"));
    assert!(is_bind_or_delete_protected_role_name(
        "schedule-invoke-abc-tool"
    ));
    // An ordinary name is protected by neither.
    assert!(!is_protected_role_name("dod-user"));
    assert!(!is_bind_or_delete_protected_role_name("dod-user"));
}

/// Also covers fix round 2's `ORDER BY` on the old-permission fetch: the
/// first PUT writes two permissions in `(verb, resource)` order that is
/// NOT alphabetical ("read" before "invoke"), and the update's reported
/// `old_permissions` must come back re-sorted ("invoke" before "read"),
/// matching `get_role`'s own ordering -- not insertion order.
#[tokio::test]
async fn put_role_creates_then_replaces_the_permission_set_atomically() {
    let (pool, _c) = test_pool().await;
    let outcome = put_role(
        &pool,
        "dod-user",
        &[
            Permission {
                verb: "read".into(),
                resource: "tool:z".into(),
            },
            Permission {
                verb: "invoke".into(),
                resource: "tool:*".into(),
            },
        ],
    )
    .await
    .unwrap();
    assert_eq!(outcome, RolePutOutcome::Created);

    let outcome2 = put_role(
        &pool,
        "dod-user",
        &[Permission {
            verb: "invoke".into(),
            resource: "tool:dod_probe".into(),
        }],
    )
    .await
    .unwrap();
    assert_eq!(
        outcome2,
        RolePutOutcome::Updated {
            old_permissions: vec![
                Permission {
                    verb: "invoke".into(),
                    resource: "tool:*".into()
                },
                Permission {
                    verb: "read".into(),
                    resource: "tool:z".into()
                },
            ]
        },
        "old_permissions must be the exact ordered (verb, resource) set, ORDER BY verb, resource"
    );

    let role = get_role(&pool, "dod-user").await.unwrap().unwrap();
    assert_eq!(
        role,
        Role {
            name: "dod-user".into(),
            permissions: vec![Permission {
                verb: "invoke".into(),
                resource: "tool:dod_probe".into()
            }],
        },
        "the OLD permissions must be gone -- PUT replaces atomically, never accumulates"
    );
}

/// The security property under test: `admin`/`schedule-invoke-*` refuse
/// both PUT and DELETE. Positive control: an ordinary role name succeeds at
/// both. Mutation that must make this fail: drop the
/// `is_protected_role_name` check from either function.
#[tokio::test]
async fn protected_role_names_refuse_put_and_delete() {
    let (pool, _c) = test_pool().await;

    put_role(&pool, "ordinary-role", &[]).await.unwrap();
    assert!(delete_role(&pool, "ordinary-role", |_| Ok(()))
        .await
        .unwrap());

    let put_err = put_role(&pool, "admin", &[]).await.unwrap_err();
    assert!(put_err.downcast_ref::<ProtectedRole>().is_some());

    let del_err = delete_role(&pool, "schedule-invoke-xyz-tool", |_| Ok(()))
        .await
        .unwrap_err();
    assert!(del_err.downcast_ref::<ProtectedRole>().is_some());
}

/// Validation happens before any write, and it aborts the WHOLE batch, not
/// just the bad entry: an update sent with one valid permission and one
/// resource string with no colon must (a) return the typed error and (b)
/// leave the role's existing permission set completely untouched -- never
/// a partial write of just the valid half. Positive control: the same
/// batch with both permissions valid succeeds and both land.
#[tokio::test]
async fn put_role_rejects_an_invalid_resource_string_and_writes_nothing() {
    let (pool, _c) = test_pool().await;

    // Positive control: two valid permissions both land.
    let ok = put_role(
        &pool,
        "partial-write-role",
        &[
            Permission {
                verb: "read".into(),
                resource: "tool:a".into(),
            },
            Permission {
                verb: "invoke".into(),
                resource: "tool:b".into(),
            },
        ],
    )
    .await
    .unwrap();
    assert_eq!(ok, RolePutOutcome::Created);

    // One valid, one malformed (no colon) -- the whole call must be refused
    // and the existing permission set must survive unchanged.
    let err = put_role(
        &pool,
        "partial-write-role",
        &[
            Permission {
                verb: "read".into(),
                resource: "tool:c".into(),
            },
            Permission {
                verb: "invoke".into(),
                resource: "no-colon-here".into(),
            },
        ],
    )
    .await
    .unwrap_err();
    assert!(err.downcast_ref::<InvalidPermission>().is_some());

    let role = get_role(&pool, "partial-write-role")
        .await
        .unwrap()
        .unwrap();
    // get_role orders `ORDER BY verb, resource`, so "invoke" sorts before
    // "read".
    assert_eq!(
        role.permissions,
        vec![
            Permission {
                verb: "invoke".into(),
                resource: "tool:b".into()
            },
            Permission {
                verb: "read".into(),
                resource: "tool:a".into()
            },
        ],
        "a refused PUT must leave the previous permission set completely untouched"
    );
}

/// Fix round 2: a duplicate `(verb, resource)` pair in one `put_role` call
/// is refused with a typed `InvalidPermission`, not left to surface as a
/// raw `role_permission` PK (`23505`) violation from the second `INSERT`.
/// Rejected outright, not deduped -- a duplicate in the request is caller
/// error. Positive control: the same list with the duplicate removed
/// succeeds and both distinct permissions land.
#[tokio::test]
async fn put_role_rejects_a_duplicate_permission_pair_and_writes_nothing() {
    let (pool, _c) = test_pool().await;

    // Positive control: no duplicate, both permissions land.
    let ok = put_role(
        &pool,
        "dup-role",
        &[
            Permission {
                verb: "invoke".into(),
                resource: "tool:a".into(),
            },
            Permission {
                verb: "read".into(),
                resource: "tool:b".into(),
            },
        ],
    )
    .await
    .unwrap();
    assert_eq!(ok, RolePutOutcome::Created);

    // A brand-new role name, so a raw DB PK violation (not this crate's
    // check) would otherwise only surface on the SECOND insert of the pair.
    let err = put_role(
        &pool,
        "dup-role-2",
        &[
            Permission {
                verb: "invoke".into(),
                resource: "tool:c".into(),
            },
            Permission {
                verb: "invoke".into(),
                resource: "tool:c".into(),
            },
        ],
    )
    .await
    .unwrap_err();
    assert!(
        err.downcast_ref::<InvalidPermission>().is_some(),
        "a duplicate (verb, resource) pair must be refused with the typed error, got: {err}"
    );

    let role = get_role(&pool, "dup-role-2").await.unwrap();
    assert!(
        role.is_none(),
        "a refused PUT with a duplicate permission must create no row"
    );
}

/// Fix round 1 (controller ruling): `put_role` validates `name` itself, not
/// just the permission list. Positive control: a well-formed name succeeds.
/// The malformed name (a space, which `valid_role_name` rejects) must
/// return `InvalidRoleName` and create no row at all.
#[tokio::test]
async fn put_role_rejects_a_malformed_role_name_and_writes_nothing() {
    let (pool, _c) = test_pool().await;

    let ok = put_role(&pool, "well-formed-name", &[]).await.unwrap();
    assert_eq!(ok, RolePutOutcome::Created);

    let err = put_role(&pool, "not a valid name", &[]).await.unwrap_err();
    assert!(err.downcast_ref::<InvalidRoleName>().is_some());

    let role = get_role(&pool, "not a valid name").await.unwrap();
    assert!(
        role.is_none(),
        "a refused PUT for a malformed name must create no row"
    );
}

#[tokio::test]
async fn delete_role_cascades_its_bindings() {
    let (pool, _c) = test_pool().await;
    put_role(
        &pool,
        "cascade-role",
        &[Permission {
            verb: "invoke".into(),
            resource: "tool:x".into(),
        }],
    )
    .await
    .unwrap();
    let role_id: uuid::Uuid = sqlx::query_scalar("SELECT id FROM role WHERE name = 'cascade-role'")
        .fetch_one(&pool)
        .await
        .unwrap();
    let user_id: uuid::Uuid = sqlx::query_scalar(
        r#"INSERT INTO "user" (username, status) VALUES ('cascade-user', 'active') RETURNING id"#,
    )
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

    assert!(delete_role(&pool, "cascade-role", |_| Ok(()))
        .await
        .unwrap());
    let remaining: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM role_binding WHERE role_id = $1")
        .bind(role_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(remaining, 0);
}

#[tokio::test]
async fn list_roles_returns_every_role_with_its_permissions() {
    let (pool, _c) = test_pool().await;
    put_role(
        &pool,
        "role-a",
        &[Permission {
            verb: "read".into(),
            resource: "tool:*".into(),
        }],
    )
    .await
    .unwrap();
    put_role(&pool, "role-b", &[]).await.unwrap();
    let roles = list_roles(&pool).await.unwrap();
    let names: Vec<&str> = roles.iter().map(|r| r.name.as_str()).collect();
    assert!(names.contains(&"role-a"));
    assert!(names.contains(&"role-b"));
}

/// Concurrency (put_role must serialise writers on the same name): under
/// READ COMMITTED, two concurrent `put_role` calls for a name with no
/// existing row can both read "does not exist" and both report `Created`
/// unless serialised by the `role:<name>` advisory lock. Fires ~20
/// concurrent `put_role` calls on one brand-new role name and asserts
/// exactly one `Created`. Mutation that must make this test fail: remove
/// the `pg_advisory_xact_lock` line from `put_role`.
#[tokio::test]
async fn concurrent_put_role_on_one_new_name_yields_exactly_one_created() {
    let (pool, _c) = test_pool().await;

    const N: usize = 20;
    let name = "concurrent-role";

    let mut handles = Vec::with_capacity(N);
    for i in 0..N {
        let pool = pool.clone();
        let perms = vec![Permission {
            verb: "invoke".into(),
            resource: format!("tool:t{i}"),
        }];
        handles.push(tokio::spawn(
            async move { put_role(&pool, name, &perms).await },
        ));
    }

    let mut created_count = 0;
    let mut updated_count = 0;
    for h in handles {
        match h
            .await
            .expect("task must not panic")
            .expect("put_role must not error")
        {
            RolePutOutcome::Created => created_count += 1,
            RolePutOutcome::Updated { .. } => updated_count += 1,
        }
    }

    assert_eq!(
        created_count, 1,
        "exactly one of {N} concurrent puts on a brand-new role name must observe no existing row"
    );
    assert_eq!(updated_count, N - 1);
}

/// A9 fix round 3, the TOCTOU fix under direct test: `delete_role`'s
/// `check` closure must see the permission set AS OF the `role:<name>`
/// lock, not a caller-side read taken beforehand. Same blocked-on-the-
/// advisory-lock pattern as
/// `rbac_bindings.rs`'s `delete_binding_blocks_on_the_role_admin_lock_then_the_lockout_invariant_holds`:
/// connection A holds the lock and widens the role's permissions (without
/// committing) while a spawned `delete_role` is observed blocked in
/// `pg_locks`; only once connection A commits does the spawned call
/// proceed, and its `check` closure must then observe the WIDENED set,
/// recorded here via a shared cell.
#[tokio::test]
async fn delete_role_checks_the_permissions_as_of_the_lock_not_a_stale_read() {
    let (pool, _c) = test_pool().await;
    put_role(
        &pool,
        "toctou-role",
        &[Permission {
            verb: "invoke".into(),
            resource: "tool:x".into(),
        }],
    )
    .await
    .unwrap();
    let role_id: uuid::Uuid = sqlx::query_scalar("SELECT id FROM role WHERE name = 'toctou-role'")
        .fetch_one(&pool)
        .await
        .unwrap();

    // Connection A: hold the exact role:toctou-role advisory lock
    // delete_role takes, on its own transaction, and widen the role's
    // permissions inside that same (uncommitted) transaction.
    let mut lock_tx = pool.begin().await.expect("begin lock-holding tx");
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind("role:toctou-role")
        .execute(&mut *lock_tx)
        .await
        .expect("acquire the role:toctou-role advisory lock");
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
        delete_role(&pool2, "toctou-role", move |permissions| {
            *seen2.lock().unwrap() = Some(permissions.to_vec());
            Ok(())
        })
        .await
    });

    // Poll pg_locks for a NOT-granted advisory-lock row -- direct proof the
    // spawned delete is blocked waiting on an advisory lock, not just slow.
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
        "delete_role(\"toctou-role\", ...) must be observed blocked in pg_locks waiting on the \
         role:toctou-role advisory lock while connection A still holds it"
    );

    // Commit the widening and release the lock; the spawned delete must
    // now proceed, load the WIDENED permissions under its own lock
    // acquisition, and pass them to `check`.
    lock_tx
        .commit()
        .await
        .expect("commit the widened permissions and release the lock");
    let result: anyhow::Result<bool> =
        tokio::time::timeout(std::time::Duration::from_secs(5), handle)
            .await
            .expect("delete_role must complete shortly after the lock is released")
            .expect("task must not panic");
    assert!(
        result.unwrap(),
        "delete_role must succeed once the lock is free"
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
        "delete_role's check closure must see the WIDENED permission set (the one committed \
         under the lock), not a stale pre-widen read: {observed:?}"
    );
}

#[test]
fn capability_tool_resources_validate_as_one_slash_and_the_wildcard_form_does_not() {
    assert!(valid_resource_string("capability:echo/echo"));
    assert!(valid_resource_string("capability:echo/some-tool"));
    assert!(
        !valid_resource_string("capability:echo/*"),
        "`*` is valid only as the whole name"
    );
    assert!(!valid_resource_string("capability:echo/"));
    assert!(!valid_resource_string("capability:/echo"));
    // Pinned (G5/G9): the validator admits two slashes, but no authorization ever asks for a two-slash
    // capability resource, so such a grant can never match anything.
    assert!(valid_resource_string("capability:echo/a/b"));
}

#[test]
fn safe_tool_name_is_the_lowercase_digit_underscore_hyphen_charset() {
    for ok in ["echo", "slow_task", "some-tool", "t2", "_x", "-x"] {
        assert!(safe_tool_name(ok), "{ok}");
    }
    for bad in [
        "",
        "Query",
        "a.b",
        "a b",
        "a/b",
        "kubeclaw/on_turn_pre",
        "tool:x",
        "é",
    ] {
        assert!(!safe_tool_name(bad), "{bad:?}");
    }
}
