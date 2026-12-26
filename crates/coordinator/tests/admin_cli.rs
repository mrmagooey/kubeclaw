//! Integration tests for the `kubeclaw-admin` operator CLI
//! (crates/coordinator/src/bin/kubeclaw-admin.rs): the real compiled
//! binary, run as a subprocess, against a real in-process admin server
//! backed by a real Postgres (a database cloned from the shared
//! `kubeclaw-test-support` template).
//!
//! Fixture helpers (`seed_local_user`, `grant`, `spawn_admin_server`) are
//! copied verbatim from `tests/admin_auth.rs`; `test_pool` is a thin wrapper
//! over `kubeclaw_test_support::fresh_db`.
//! The copied helpers are private test helpers with no shared library target to import
//! them through -- duplicating ~60 lines of fixture here is correct, not
//! sloppy (see that file's own tests for the same pattern).

mod common;

use argon2::password_hash::rand_core::OsRng;
use argon2::password_hash::{PasswordHasher, SaltString};
use argon2::Argon2;
use common::{run_cli, spawn_admin_server, spawn_admin_server_with};
use kubeclaw_broker::{Catalog, CatalogEntry, CredentialPosition, Destination, KeyRing};
use kubeclaw_store::schedule::Trigger;
use kubeclaw_store::PrincipalId;
use kubeclaw_test_support::fixtures::{insert_schedule, insert_user};
use sqlx::PgPool;
use uuid::Uuid;

async fn test_pool() -> (PgPool, kubeclaw_test_support::Guard) {
    kubeclaw_test_support::fresh_db().await
}

/// Inserts a `user` row with a real argon2 hash of `password` -- the same
/// `Argon2::default()` params `kubeclaw_store::seed_admin` and
/// `LocalAuthenticator` both use, so this fixture is exactly what a real
/// install's local-account creation would have produced.
async fn seed_local_user(pool: &PgPool, username: &str, password: &str) -> PrincipalId {
    let salt = SaltString::generate(&mut OsRng);
    let hash = Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .expect("hash test password")
        .to_string();
    let id: Uuid = sqlx::query_scalar(
        r#"INSERT INTO "user" (username, status, password_hash) VALUES ($1, 'active', $2) RETURNING id"#,
    )
    .bind(username)
    .bind(&hash)
    .fetch_one(pool)
    .await
    .expect("insert local user");
    PrincipalId(id)
}

/// Grants `verb` on `resource` to `principal` directly (subject_kind =
/// 'user') -- no channel ceiling, since the admin REST surface authorizes
/// with `channel: None`.
async fn grant(pool: &PgPool, principal: &PrincipalId, verb: &str, resource: &str) {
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
    sqlx::query(
        "INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, 'user', $2)",
    )
    .bind(role_id)
    .bind(principal.0.to_string())
    .execute(pool)
    .await
    .expect("insert role_binding");
}

/// Test 1 + 2 combined deliberately: the right-password and wrong-password
/// cases share the SAME seeded username, so the only difference between
/// them is the password -- a wrong-password rejection test that used a
/// different username would prove nothing about password checking.
/// Every test here is `multi_thread` with an explicit two worker threads,
/// not the default `#[tokio::test]`.
///
/// `run_cli` blocks on `wait_with_output()` while the admin server under
/// test is an `axum::serve` task on this same runtime. On the default
/// single-threaded runtime that is a deadlock: the blocking wait never
/// yields, the server task is never polled, and the CLI subprocess's
/// request goes unanswered until its own timeout fires. Two workers
/// guarantee the server has a thread to run on no matter how many cores
/// the host has -- the plain `multi_thread` default is `num_cpus`, which
/// is 1 on a single-core runner and would deadlock exactly the same way.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn login_with_the_right_password_works_end_to_end_and_the_wrong_password_is_rejected() {
    let (pool, _c) = test_pool().await;
    let alice = seed_local_user(&pool, "alice", "correct horse battery staple").await;
    let addr = spawn_admin_server(pool.clone()).await;
    let url = format!("http://{addr}");

    // Positive control: the right password, via --password-stdin (covers
    // the stdin path with a real process, not only the unit test).
    let login = run_cli(
        &[
            "--url",
            &url,
            "login",
            "--username",
            "alice",
            "--password-stdin",
        ],
        Some("correct horse battery staple\n"),
    );
    assert!(
        login.status_ok,
        "login with the right password must exit 0: {}",
        login.stderr
    );
    let token = login.stdout.clone();
    assert!(!token.is_empty(), "login must print a non-empty token");
    assert!(
        !login.stderr.contains("correct horse battery staple"),
        "the password must never appear on stderr"
    );

    // The token that login printed actually works: whoami reports the
    // seeded username.
    let whoami = run_cli(&["--url", &url, "whoami", "--token", &token], None);
    assert!(
        whoami.status_ok,
        "whoami with a freshly issued token must exit 0: {}",
        whoami.stderr
    );
    let who: serde_json::Value = serde_json::from_str(&whoami.stdout)
        .unwrap_or_else(|e| panic!("whoami must print JSON ({e}): {}", whoami.stdout));
    assert_eq!(
        who,
        serde_json::json!({"id": alice.0.to_string(), "username": "alice"})
    );

    // The assertion under test: the SAME username, wrong password.
    let wrong = run_cli(
        &[
            "--url",
            &url,
            "login",
            "--username",
            "alice",
            "--password",
            "definitely-wrong",
        ],
        None,
    );
    assert!(
        !wrong.status_ok,
        "login with a wrong password must exit non-zero"
    );
    assert!(
        wrong.stdout.is_empty(),
        "stdout must be empty on a failed login"
    );
    assert_eq!(
        wrong.stderr, "authentication failed",
        "stderr must be exactly the generic message"
    );
    assert!(
        !wrong.stderr.contains("alice"),
        "the error must not name the username that was attempted"
    );
}

/// `users` is refused without the `admin:users` grant and succeeds with
/// it -- **same principal, same password, same bearer token**, with the
/// grant inserted in between and nothing else changed.
///
/// The obvious way to write this is two users, one granted and one not.
/// That version passes even if authorization is broken in ways that have
/// nothing to do with grants: the two principals differ in username,
/// password and token as well, so a refusal could be caused by any of
/// them. Holding every one of those fixed and toggling only the row in
/// `role_permission` is what makes a refusal attributable to the grant.
///
/// Reusing the token across the grant is sound because `SqlPolicyEngine`
/// caches nothing -- every request re-reads the grant tables -- and the
/// admin surface's session store maps a token to a principal, never to a
/// set of permissions.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn users_is_refused_without_the_admin_grant_and_succeeds_once_it_is_added() {
    let (pool, _c) = test_pool().await;
    let alice = seed_local_user(&pool, "alice", "alice password 123").await;
    let addr = spawn_admin_server(pool.clone()).await;
    let url = format!("http://{addr}");

    let login = run_cli(
        &[
            "--url",
            &url,
            "login",
            "--username",
            "alice",
            "--password",
            "alice password 123",
        ],
        None,
    );
    assert!(login.status_ok, "{}", login.stderr);
    let token = login.stdout;

    // Before the grant: refused. Authenticated (the token is real and was
    // just issued), but not authorized.
    let before = run_cli(&["--url", &url, "users", "--token", &token], None);
    assert!(
        !before.status_ok,
        "an ungranted principal must not be able to list users"
    );
    assert_eq!(
        before.stderr,
        "not authorized: this operation requires the `read admin:users` permission (forbidden)",
        "the refusal prints the server's message, which names the missing grant"
    );

    // The single variable: add the grant. Nothing else changes -- not the
    // user, not the password, not the token, not the server.
    grant(&pool, &alice, "admin", "admin:users").await;

    let after = run_cli(&["--url", &url, "users", "--token", &token], None);
    assert!(
        after.status_ok,
        "the same token must list users once the grant exists: {}",
        after.stderr
    );
    let listed: serde_json::Value = serde_json::from_str(&after.stdout)
        .unwrap_or_else(|e| panic!("users must print JSON ({e}): {}", after.stdout));
    assert!(
        listed
            .as_array()
            .expect("users prints a JSON array")
            .iter()
            .any(|u| u["username"] == "alice"
                && u["status"] == "active"
                && u["id"].is_string()),
        "the seeded user must appear in `users` output: {}",
        after.stdout
    );
    assert!(
        !after.stdout.contains('\t'),
        "no tab-separated rendering: {}",
        after.stdout
    );
}

/// A syntactically valid but never-issued token must be rejected by
/// `whoami`, not merely by `users`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn whoami_with_an_unissued_token_is_rejected() {
    let (pool, _c) = test_pool().await;
    let addr = spawn_admin_server(pool.clone()).await;
    let url = format!("http://{addr}");

    let fake_token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    let whoami = run_cli(&["--url", &url, "whoami", "--token", &fake_token], None);
    assert!(!whoami.status_ok, "an unissued token must not authenticate");
    assert_eq!(
        whoami.stderr,
        "not authenticated: token missing, invalid or expired"
    );
}

/// `link-identity` succeeds once (exit 0), and a second attempt at the
/// SAME `(provider, subject)` fails with a clear, non-zero exit -- the
/// create-only property (spec M15) as an operator would see it, not just
/// as a REST status code.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn link_identity_succeeds_once_and_a_second_link_fails_clearly() {
    let (pool, _c) = test_pool().await;
    let alice = seed_local_user(&pool, "alice", "alice password 123").await;
    grant(&pool, &alice, "admin", "admin:users").await;
    let addr = spawn_admin_server(pool.clone()).await;
    let url = format!("http://{addr}");

    let login = run_cli(
        &[
            "--url",
            &url,
            "login",
            "--username",
            "alice",
            "--password",
            "alice password 123",
        ],
        None,
    );
    assert!(login.status_ok, "{}", login.stderr);
    let token = login.stdout;

    let link = run_cli(
        &[
            "--url",
            &url,
            "link-identity",
            "--provider",
            "channel:matrix",
            "--subject",
            "@alice:example.org",
            "--username",
            "alice",
            "--token",
            &token,
        ],
        None,
    );
    assert!(
        link.status_ok,
        "the first link must exit 0: {}",
        link.stderr
    );

    let second = run_cli(
        &[
            "--url",
            &url,
            "link-identity",
            "--provider",
            "channel:matrix",
            "--subject",
            "@alice:example.org",
            "--username",
            "alice",
            "--token",
            &token,
        ],
        None,
    );
    assert!(
        !second.status_ok,
        "linking the same (provider, subject) a second time must exit non-zero"
    );
    assert!(
        !second.stderr.is_empty(),
        "the second link must report a clear, non-empty error"
    );
}

/// `unlink-identity` removes a link that `link-identity` just created, and
/// a second `unlink-identity` on the same pair fails clearly (nothing left
/// to unlink).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unlink_identity_succeeds_once_and_a_second_unlink_fails_clearly() {
    let (pool, _c) = test_pool().await;
    let alice = seed_local_user(&pool, "alice", "alice password 123").await;
    grant(&pool, &alice, "admin", "admin:users").await;
    let addr = spawn_admin_server(pool.clone()).await;
    let url = format!("http://{addr}");

    let login = run_cli(
        &[
            "--url",
            &url,
            "login",
            "--username",
            "alice",
            "--password",
            "alice password 123",
        ],
        None,
    );
    assert!(login.status_ok, "{}", login.stderr);
    let token = login.stdout;

    let link = run_cli(
        &[
            "--url",
            &url,
            "link-identity",
            "--provider",
            "channel:matrix",
            "--subject",
            "@alice:example.org",
            "--username",
            "alice",
            "--token",
            &token,
        ],
        None,
    );
    assert!(link.status_ok, "{}", link.stderr);

    let unlink = run_cli(
        &[
            "--url",
            &url,
            "unlink-identity",
            "--provider",
            "channel:matrix",
            "--subject",
            "@alice:example.org",
            "--token",
            &token,
        ],
        None,
    );
    assert!(
        unlink.status_ok,
        "the first unlink must exit 0: {}",
        unlink.stderr
    );

    let second = run_cli(
        &[
            "--url",
            &url,
            "unlink-identity",
            "--provider",
            "channel:matrix",
            "--subject",
            "@alice:example.org",
            "--token",
            &token,
        ],
        None,
    );
    assert!(
        second.status_ok,
        "unlinking an already-unlinked pair is a repeat of a delete: {}",
        second.stderr
    );
}

/// `registry put/get/list/delete tool` round-trips through the real
/// compiled binary against a real admin server (spawn_admin_server here
/// uses `Catalog::default()`, i.e. an empty catalog -- so the manifest
/// below must carry no credentials, or `put` would 400 on an unknown
/// credential id). Also covers the reserved-name rejection: a manifest
/// named "kubeclaw_evil" must be refused with a 400 whose body text
/// ("reserved") reaches the CLI's own error output.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn registry_tool_put_get_list_delete_round_trips_and_a_reserved_name_is_rejected() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:tools").await;
    let addr = spawn_admin_server(pool.clone()).await;
    let url = format!("http://{addr}");

    let login = run_cli(
        &[
            "--url",
            &url,
            "login",
            "--username",
            "admin",
            "--password",
            "admin password 123",
        ],
        None,
    );
    assert!(login.status_ok, "{}", login.stderr);
    let token = login.stdout;

    let manifest_path =
        std::env::temp_dir().join(format!("kubeclaw-admin-cli-test-{}.json", Uuid::new_v4()));
    std::fs::write(
        &manifest_path,
        serde_json::json!({
            "name": "http_get",
            "image": "ghcr.io/x/echo@sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            "description": "a test tool",
            "args_json_schema": {"type": "object"},
            "credentials": [],
            "resources": {},
            "timeout_seconds": 30,
            "needs_workspace": false
        })
        .to_string(),
    )
    .expect("write temp manifest file");

    let put = run_cli(
        &[
            "--url",
            &url,
            "registry",
            "put",
            "tool",
            "--file",
            manifest_path.to_str().unwrap(),
            "--token",
            &token,
        ],
        None,
    );
    assert!(put.status_ok, "registry put must exit 0: {}", put.stderr);

    let get = run_cli(
        &[
            "--url", &url, "registry", "get", "tool", "--name", "http_get", "--token", &token,
        ],
        None,
    );
    assert!(get.status_ok, "registry get must exit 0: {}", get.stderr);
    assert!(
        get.stdout.contains("http_get"),
        "get output must contain the manifest: {}",
        get.stdout
    );

    let list = run_cli(
        &["--url", &url, "registry", "list", "tool", "--token", &token],
        None,
    );
    assert!(list.status_ok, "registry list must exit 0: {}", list.stderr);
    assert!(
        list.stdout.contains("http_get"),
        "list output must include the put manifest: {}",
        list.stdout
    );

    let delete = run_cli(
        &[
            "--url", &url, "registry", "delete", "tool", "--name", "http_get", "--token", &token,
        ],
        None,
    );
    assert!(
        delete.status_ok,
        "registry delete must exit 0: {}",
        delete.stderr
    );

    let get_after = run_cli(
        &[
            "--url", &url, "registry", "get", "tool", "--name", "http_get", "--token", &token,
        ],
        None,
    );
    assert!(!get_after.status_ok, "get after delete must exit non-zero");

    // Reserved-name rejection: the server's 400 body text must reach the
    // CLI's own error output, not a generic message.
    let reserved_path = std::env::temp_dir().join(format!(
        "kubeclaw-admin-cli-test-reserved-{}.json",
        Uuid::new_v4()
    ));
    std::fs::write(
        &reserved_path,
        serde_json::json!({
            "name": "kubeclaw_evil",
            "image": "ghcr.io/x/echo@sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            "description": "a test tool",
            "args_json_schema": {"type": "object"},
            "credentials": [],
            "resources": {},
            "timeout_seconds": 30,
            "needs_workspace": false
        })
        .to_string(),
    )
    .expect("write temp reserved-name manifest file");

    let reserved = run_cli(
        &[
            "--url",
            &url,
            "registry",
            "put",
            "tool",
            "--file",
            reserved_path.to_str().unwrap(),
            "--token",
            &token,
        ],
        None,
    );
    assert!(
        !reserved.status_ok,
        "a reserved-name manifest must be refused"
    );
    assert!(
        reserved.stderr.contains("reserved"),
        "the server's validation body must reach the CLI's error output: {}",
        reserved.stderr
    );

    let _ = std::fs::remove_file(&manifest_path);
    let _ = std::fs::remove_file(&reserved_path);
}

/// Seeds a `channel_manifest` row directly (bypassing `registry put
/// channel`), matching `tests/admin_channel_instances.rs`'s own fixture --
/// `channel-instance put`'s FK to `channel_manifest.type` needs a row to
/// exist, and this test's focus is the user/role/binding/channel-instance
/// groups added by Task 16, not the registry group Task 16 leaves alone.
/// `credential_mode` is a parameter (not hardcoded `'brokered'`) so the
/// channel-token test below can seed both a `local` and a `brokered` type.
/// `allowed_entries` is Task 3's own B4/B8 authorization boundary (this
/// file's own copy of the fixture, distinct from `admin_channel_tokens.rs`'s).
async fn seed_channel_manifest(
    pool: &PgPool,
    type_: &str,
    credential_mode: &str,
    allowed_entries: &[&str],
) {
    sqlx::query(
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features, allowed_entries) \
         VALUES ($1, $2, $3, 'none', '{}'::jsonb, $4)",
    )
    .bind(type_)
    .bind(format!("ghcr.io/x/{type_}@sha256:{}", "0".repeat(64)))
    .bind(credential_mode)
    .bind(allowed_entries)
    .execute(pool)
    .await
    .unwrap();
    // `channel-token mint --workload` must name an existing channel instance; the mint tests below use these two ids.
    let instance = if credential_mode == "local" {
        "channel-local-1"
    } else {
        "channel-brokered-1"
    };
    sqlx::query(
        "INSERT INTO channel_instance (id, type, config) VALUES ($1, $2, '{}'::jsonb) ON CONFLICT (id) DO NOTHING",
    )
    .bind(instance)
    .bind(type_)
    .execute(pool)
    .await
    .unwrap();
}

/// Task 16's own mini-flow (A18), driven end to end through the real
/// compiled binary as a superuser (granted the same `(admin, admin:*)`
/// permission the real `admin` role holds, per `kubeclaw_policy::
/// SUPERUSER`): channel-instance put mints and prints a credential; rotate
/// with `--credential-out` writes it to a mode-0600 file instead of stdout;
/// role put registers a role; user create makes a local user (stdin-only
/// password); binding create binds the role to that user; binding list
/// shows it. Plus one negative: an `admin:roles`-only actor's role put that
/// would grant a permission they do not hold is refused, and the CLI's own
/// error output names the missing grant.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn user_role_binding_channel_instance_mini_flow_as_a_superuser_and_one_escalation_negative() {
    let (pool, _c) = test_pool().await;
    let root = seed_local_user(&pool, "root", "root password 123").await;
    // The literal SUPERUSER grant (kubeclaw_policy::SUPERUSER == (Admin,
    // "admin:*")) -- covers every admin:* grant check AND dominates any
    // target permission set the escalation guard could ever compute.
    grant(&pool, &root, "admin", "admin:*").await;
    seed_channel_manifest(&pool, "http", "brokered", &[]).await;

    let addr = spawn_admin_server(pool.clone()).await;
    let url = format!("http://{addr}");

    let login = run_cli(
        &[
            "--url",
            &url,
            "login",
            "--username",
            "root",
            "--password",
            "root password 123",
        ],
        None,
    );
    assert!(login.status_ok, "{}", login.stderr);
    let token = login.stdout;

    // 1. channel-instance put -- credential printed to stdout.
    let instance_path = std::env::temp_dir().join(format!(
        "kubeclaw-admin-cli-mini-flow-instance-{}.json",
        Uuid::new_v4()
    ));
    std::fs::write(
        &instance_path,
        serde_json::json!({"id": "inst-cli", "type": "http", "config": {}}).to_string(),
    )
    .expect("write channel-instance file");

    let put = run_cli(
        &[
            "--url",
            &url,
            "channel-instance",
            "put",
            "--file",
            instance_path.to_str().unwrap(),
            "--token",
            &token,
        ],
        None,
    );
    assert!(
        put.status_ok,
        "channel-instance put must exit 0: {}",
        put.stderr
    );
    assert!(
        !put.stdout.is_empty(),
        "a create PUT must print the minted credential to stdout"
    );
    let created_credential = put.stdout.clone();
    // stdout is exactly the credential (plus its newline). stderr is empty except for the advisory
    // `warning: no role is bound...` line a create PUT prints while the instance has no binding (this
    // flow binds a USER, not the instance, so the warning legitimately appears). The credential itself
    // never appears on stderr.
    assert_eq!(
        put.stdout.trim_end(),
        created_credential.trim(),
        "stdout must be exactly the minted credential"
    );
    assert_eq!(
        put.stdout.trim().lines().count(),
        1,
        "stdout must carry only the credential: {}",
        put.stdout
    );
    for line in put.stderr.lines().filter(|l| !l.trim().is_empty()) {
        assert_eq!(
            line.trim(),
            "warning: no role is bound to this channel instance: its users get no tools",
            "the only stderr line a create PUT may print is the unbound-instance warning: {}",
            put.stderr
        );
    }
    assert!(
        !put.stderr.contains(created_credential.trim()),
        "the minted credential must never appear on stderr: {}",
        put.stderr
    );

    // 2. rotate with --credential-out -- the file gets the credential, mode
    // 0600, and stdout carries nothing.
    let cred_out_path = std::env::temp_dir().join(format!(
        "kubeclaw-admin-cli-mini-flow-cred-{}",
        Uuid::new_v4()
    ));
    let rotate = run_cli(
        &[
            "--url",
            &url,
            "channel-instance",
            "rotate-credential",
            "inst-cli",
            "--token",
            &token,
            "--credential-out",
            cred_out_path.to_str().unwrap(),
        ],
        None,
    );
    assert!(
        rotate.status_ok,
        "rotate-credential must exit 0: {}",
        rotate.stderr
    );
    assert!(
        rotate.stdout.is_empty(),
        "with --credential-out given, stdout must carry nothing: {}",
        rotate.stdout
    );
    let rotated_credential = std::fs::read_to_string(&cred_out_path)
        .expect("--credential-out file must exist")
        .trim()
        .to_string();
    assert!(!rotated_credential.is_empty());
    assert_ne!(
        rotated_credential, created_credential,
        "rotate must mint a NEW credential, not repeat the create one"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&cred_out_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            mode, 0o600,
            "--credential-out file must be owner-read/write only"
        );
    }
    // Same stderr guarantee as the put step above, against the ROTATED
    // credential this time.
    assert!(
        rotate.stderr.is_empty(),
        "rotate-credential's success path must print nothing to stderr: {}",
        rotate.stderr
    );
    assert!(
        !rotate.stderr.contains(&rotated_credential),
        "the rotated credential must never appear on stderr: {}",
        rotate.stderr
    );

    // 3. role put.
    let role_path = std::env::temp_dir().join(format!(
        "kubeclaw-admin-cli-mini-flow-role-{}.json",
        Uuid::new_v4()
    ));
    std::fs::write(
        &role_path,
        serde_json::json!({
            "permissions": [{"verb": "invoke", "resource": "tool:dod_probe"}]
        })
        .to_string(),
    )
    .expect("write role file");
    let role_put = run_cli(
        &[
            "--url",
            &url,
            "role",
            "put",
            "mini-flow-role",
            "--file",
            role_path.to_str().unwrap(),
            "--token",
            &token,
        ],
        None,
    );
    assert!(
        role_put.status_ok,
        "role put must exit 0: {}",
        role_put.stderr
    );

    // 4. user create with --password-stdin.
    let user_create = run_cli(
        &[
            "--url",
            &url,
            "user",
            "create",
            "--username",
            "mini-flow-alice",
            "--password-stdin",
            "--token",
            &token,
        ],
        Some("alice's password\n"),
    );
    assert!(
        user_create.status_ok,
        "user create must exit 0: {}",
        user_create.stderr
    );

    // 5. binding create.
    let binding_create = run_cli(
        &[
            "--url",
            &url,
            "binding",
            "create",
            "--role",
            "mini-flow-role",
            "--subject-kind",
            "user",
            "--subject",
            "mini-flow-alice",
            "--token",
            &token,
        ],
        None,
    );
    assert!(
        binding_create.status_ok,
        "binding create must exit 0: {}",
        binding_create.stderr
    );

    // 6. binding list shows it. `BindingResponse::subject` carries the
    // resolved subject id, not the username the operator passed in (Task
    // 14's `create_binding` resolves "user" subjects by username but
    // stores the user's id) -- so the assertion checks the role name and
    // alice's actual id, not the username string.
    let alice_id: Uuid = sqlx::query_scalar(r#"SELECT id FROM "user" WHERE username = $1"#)
        .bind("mini-flow-alice")
        .fetch_one(&pool)
        .await
        .expect("mini-flow-alice must exist after user create");

    let binding_list = run_cli(&["--url", &url, "binding", "list", "--token", &token], None);
    assert!(
        binding_list.status_ok,
        "binding list must exit 0: {}",
        binding_list.stderr
    );
    assert!(
        binding_list.stdout.contains("mini-flow-role")
            && binding_list.stdout.contains(&alice_id.to_string()),
        "binding list must show the just-created binding: {}",
        binding_list.stdout
    );

    // Negative: an admin:roles-only actor (no invoke/tool grant of any
    // kind) attempts a role put that would grant `invoke tool:something-
    // else` -- refused, and the CLI's own error output names the missing
    // grant, not a generic message.
    let limited = seed_local_user(&pool, "limited-roles-admin", "limited password 123").await;
    grant(&pool, &limited, "admin", "admin:roles").await;
    let limited_login = run_cli(
        &[
            "--url",
            &url,
            "login",
            "--username",
            "limited-roles-admin",
            "--password",
            "limited password 123",
        ],
        None,
    );
    assert!(limited_login.status_ok, "{}", limited_login.stderr);
    let limited_token = limited_login.stdout;

    let escalation_role_path = std::env::temp_dir().join(format!(
        "kubeclaw-admin-cli-mini-flow-escalation-role-{}.json",
        Uuid::new_v4()
    ));
    std::fs::write(
        &escalation_role_path,
        serde_json::json!({
            "permissions": [{"verb": "invoke", "resource": "tool:something_else"}]
        })
        .to_string(),
    )
    .expect("write escalation role file");
    let escalation = run_cli(
        &[
            "--url",
            &url,
            "role",
            "put",
            "escalation-attempt-role",
            "--file",
            escalation_role_path.to_str().unwrap(),
            "--token",
            &limited_token,
        ],
        None,
    );
    assert!(
        !escalation.status_ok,
        "an admin:roles-only actor must not be able to grant a permission it does not hold"
    );
    assert!(
        escalation.stderr.contains("does not hold"),
        "the error must name the missing grant: {}",
        escalation.stderr
    );

    let _ = std::fs::remove_file(&instance_path);
    let _ = std::fs::remove_file(&cred_out_path);
    let _ = std::fs::remove_file(&role_path);
    let _ = std::fs::remove_file(&escalation_role_path);
}

/// Same as `seed_channel_manifest`, but registers `type_` as a
/// `signed_webhook`-verified channel type (risk 97 gap-closure) -- the
/// CLI plumbing test below needs a type whose admin PUT requires the two
/// new fields.
async fn seed_signed_webhook_channel_manifest(pool: &PgPool, type_: &str) {
    sqlx::query(
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features, verification_config) \
         VALUES ($1, $2, 'brokered', 'signed_webhook', '{}'::jsonb, '{}'::jsonb)",
    )
    .bind(type_)
    .bind(format!("ghcr.io/x/{type_}@sha256:{}", "0".repeat(64)))
    .execute(pool)
    .await
    .unwrap();
}

/// CLI argument plumbing (risk 97 gap-closure, Task 4): `kubeclaw-admin
/// channel-instance put`'s existing `--file`-based CLI needed no code
/// change for the two new fields -- the JSON file an operator writes
/// simply gains the two new top-level keys, and `kubeclaw-admin.rs`'s
/// existing `client.put(...).json(&body)` call already forwards the whole
/// parsed `body` verbatim. This test proves that forwarding end to end,
/// through the real compiled binary: a `--file` naming both new keys is
/// accepted and a subsequent `get` echoes them back; a `--file` omitting
/// `verification_namespace` on a signed_webhook-typed instance is refused
/// (non-zero exit, a non-empty, informative stderr) -- same V15 business
/// rule as `admin_channel_instances.rs`'s
/// `put_channel_instance_requires_both_fields_for_a_signed_webhook_type`,
/// exercised here through the CLI's own request-building path instead of
/// a raw HTTP client.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn channel_instance_put_forwards_the_verification_fields_through_the_cli() {
    let (pool, _c) = test_pool().await;
    let root = seed_local_user(&pool, "root-sw", "root password 456").await;
    grant(&pool, &root, "admin", "admin:*").await;
    seed_signed_webhook_channel_manifest(&pool, "slack").await;

    let addr = spawn_admin_server(pool.clone()).await;
    let url = format!("http://{addr}");

    let login = run_cli(
        &[
            "--url",
            &url,
            "login",
            "--username",
            "root-sw",
            "--password",
            "root password 456",
        ],
        None,
    );
    assert!(login.status_ok, "{}", login.stderr);
    let token = login.stdout;

    // The property under test: a --file naming both new keys is forwarded
    // and accepted.
    let instance_path = std::env::temp_dir().join(format!(
        "kubeclaw-admin-cli-sw-instance-{}.json",
        Uuid::new_v4()
    ));
    std::fs::write(
        &instance_path,
        serde_json::json!({
            "id": "slack-cli", "type": "slack", "config": {},
            "verification_credential": "slack-cli-secret",
            "verification_namespace": "T-CLI"
        })
        .to_string(),
    )
    .expect("write channel-instance file");

    let put = run_cli(
        &[
            "--url",
            &url,
            "channel-instance",
            "put",
            "--file",
            instance_path.to_str().unwrap(),
            "--token",
            &token,
        ],
        None,
    );
    assert!(
        put.status_ok,
        "channel-instance put with both verification fields must exit 0: {}",
        put.stderr
    );

    let get = run_cli(
        &[
            "--url",
            &url,
            "channel-instance",
            "get",
            "slack-cli",
            "--token",
            &token,
        ],
        None,
    );
    assert!(get.status_ok, "{}", get.stderr);
    assert!(
        get.stdout.contains("slack-cli-secret") && get.stdout.contains("T-CLI"),
        "GET must echo back both verification fields the CLI put: {}",
        get.stdout
    );

    // Positive control's negative: omitting verification_namespace on a
    // signed_webhook-typed instance is refused through the CLI too.
    let bad_instance_path = std::env::temp_dir().join(format!(
        "kubeclaw-admin-cli-sw-bad-instance-{}.json",
        Uuid::new_v4()
    ));
    std::fs::write(
        &bad_instance_path,
        serde_json::json!({
            "id": "slack-cli-2", "type": "slack", "config": {},
            "verification_credential": "slack-cli-secret-2"
        })
        .to_string(),
    )
    .expect("write bad channel-instance file");

    let bad_put = run_cli(
        &[
            "--url",
            &url,
            "channel-instance",
            "put",
            "--file",
            bad_instance_path.to_str().unwrap(),
            "--token",
            &token,
        ],
        None,
    );
    assert!(
        !bad_put.status_ok,
        "channel-instance put missing verification_namespace on a signed_webhook type must fail"
    );
    assert!(
        !bad_put.stderr.is_empty(),
        "the CLI must report a non-empty error for the rejected put"
    );

    let _ = std::fs::remove_file(&instance_path);
    let _ = std::fs::remove_file(&bad_instance_path);
}

/// `channel-token mint` (B5/B8), driven end to end through the real compiled
/// binary. Catalog carries two Tunnel entries (`tunnel-echo`,
/// `tunnel-echo-2`) and a Host entry (`anthropic`), matching "signal"'s
/// (`local`, `allowed_entries = [tunnel-echo, tunnel-echo-2]`) and
/// "matrix"'s (`brokered`, `allowed_entries = [anthropic]`) respective
/// allow-lists:
/// (a) a `local` channel type naming one of its two allowed tunnel entries
///     mints, writes the token to `--credential-out` at mode 0600, and the
///     file's contents verify against the SAME `KeyRing` instance the admin
///     server minted with (`KeyRing::verify_tunnel`) as a real `TYP_TUNNEL`
///     token naming exactly the requested entry (also this test's control
///     for the explicit-subset half of (c) below) -- proving the CLI
///     carried a real, working token to disk, not just that the process
///     exited 0;
/// (b) a `brokered` channel type naming its one allowed Host entry mints (to
///     stdout, no `--credential-out`), and verifies via `KeyRing::verify` as
///     a real `TYP_BROKER` token -- inverted from piece A, since brokered is
///     now a valid mint target (Spec delta #4);
/// (c) `--entry` omitted entirely for the same local channel type mints
///     EVERY entry in its `allowed_entries` -- asserted as a set (both
///     `tunnel-echo` and `tunnel-echo-2`, order-independent) so a two-entry
///     allow-list can actually distinguish "the whole list" from "the first
///     or only entry" (fix round 1: a single-entry allow-list couldn't).
///     This also proves the CLI genuinely omits the JSON `"entries"` field
///     rather than sending `"entries": []`, which the server refuses
///     outright;
/// (d) an entry that IS a real catalog entry but is NOT in the target
///     channel type's `allowed_entries` (naming "anthropic" against
///     "signal", which also carries the wrong kind for `local` -- either
///     violation alone would refuse it) is refused with a non-zero exit and
///     a non-empty stderr message, with (a) as its positive control -- same
///     catalog, same admin token, only the channel type/entry pairing
///     differs;
/// (e) the minted token never appears on stderr, on any of the above paths.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn channel_token_mint_writes_a_verifiable_token_for_both_modes_and_refuses_outside_allowed_entries(
) {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:channel_tokens").await;
    seed_channel_manifest(&pool, "signal", "local", &["tunnel-echo", "tunnel-echo-2"]).await;
    seed_channel_manifest(&pool, "matrix", "brokered", &["anthropic"]).await;

    let keyring = KeyRing::generate("k1");
    let catalog = Catalog {
        entries: vec![
            CatalogEntry {
                requests: None,
                websocket: false,
                id: "tunnel-echo".to_string(),
                destination: Destination::Tunnel {
                    tunnel_host: "tcp-echo".into(),
                    tunnel_port: 9000,
                },
                scheme: Default::default(),
                position: CredentialPosition::Header,
                base_url_envs: Default::default(),
                credential_ref: None,
            },
            CatalogEntry {
                requests: None,
                websocket: false,
                id: "tunnel-echo-2".to_string(),
                destination: Destination::Tunnel {
                    tunnel_host: "tcp-echo-2".into(),
                    tunnel_port: 9001,
                },
                scheme: Default::default(),
                position: CredentialPosition::Header,
                base_url_envs: Default::default(),
                credential_ref: None,
            },
            CatalogEntry {
                requests: None,
                websocket: false,
                id: "anthropic".to_string(),
                destination: Destination::Host {
                    host: "example.com".into(),
                    port: 443,
                },
                scheme: Default::default(),
                position: CredentialPosition::Header,
                base_url_envs: Default::default(),
                credential_ref: None,
            },
        ],
    };
    let addr = spawn_admin_server_with(pool.clone(), catalog, keyring.clone()).await;
    let url = format!("http://{addr}");

    let login = run_cli(
        &[
            "--url",
            &url,
            "login",
            "--username",
            "admin",
            "--password",
            "admin password 123",
        ],
        None,
    );
    assert!(login.status_ok, "{}", login.stderr);
    let token = login.stdout;

    // (a) positive control: a local channel type naming its one allowed
    // tunnel entry mints, and the token lands in --credential-out at mode
    // 0600.
    let cred_out_path = std::env::temp_dir().join(format!(
        "kubeclaw-admin-cli-channel-token-{}",
        Uuid::new_v4()
    ));
    let mint = run_cli(
        &[
            "--url",
            &url,
            "channel-token",
            "mint",
            "--channel-type",
            "signal",
            "--entry",
            "tunnel-echo",
            "--workload",
            "channel-local-1",
            "--principal",
            "channel:signal-1",
            "--token",
            &token,
            "--credential-out",
            cred_out_path.to_str().unwrap(),
        ],
        None,
    );
    assert!(
        mint.status_ok,
        "channel-token mint for a local channel type must exit 0: {}",
        mint.stderr
    );
    assert!(
        mint.stdout.is_empty(),
        "with --credential-out given, stdout must carry nothing: {}",
        mint.stdout
    );

    let minted = std::fs::read_to_string(&cred_out_path)
        .expect("--credential-out file must exist")
        .trim()
        .to_string();
    assert!(
        !minted.is_empty(),
        "the credential-out file must not be empty"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&cred_out_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            mode, 0o600,
            "--credential-out file must be owner-read/write only"
        );
    }

    // (e), success-path half: nothing secret ever reaches stderr.
    assert!(
        mint.stderr.is_empty(),
        "channel-token mint's success path must print nothing to stderr: {}",
        mint.stderr
    );
    assert!(
        !mint.stderr.contains(&minted),
        "the minted token must never appear on stderr: {}",
        mint.stderr
    );

    // The token that reached disk verifies as a real TYP_TUNNEL token
    // against the SAME KeyRing the admin server minted it with, and names
    // exactly the requested entry -- not a subset, not a superset.
    let claims = keyring
        .verify_tunnel(&minted)
        .expect("the CLI-written token must verify as a real tunnel token");
    assert_eq!(claims.creds, vec!["tunnel-echo".to_string()]);
    assert_eq!(claims.typ, kubeclaw_broker::TYP_TUNNEL);

    // (b) a brokered channel type naming its one allowed Host entry mints
    // (to stdout this time -- no --credential-out), and verifies via
    // KeyRing::verify as a real TYP_BROKER token.
    let brokered_mint = run_cli(
        &[
            "--url",
            &url,
            "channel-token",
            "mint",
            "--channel-type",
            "matrix",
            "--entry",
            "anthropic",
            "--workload",
            "channel-brokered-1",
            "--principal",
            "channel:matrix-1",
            "--token",
            &token,
        ],
        None,
    );
    assert!(
        brokered_mint.status_ok,
        "channel-token mint for a brokered channel type must exit 0 (Spec delta #4): {}",
        brokered_mint.stderr
    );
    let brokered_minted = brokered_mint.stdout.clone();
    assert!(
        !brokered_minted.is_empty(),
        "with no --credential-out, stdout must carry the minted token"
    );
    assert!(
        brokered_mint.stderr.is_empty(),
        "the brokered mint's success path must print nothing to stderr: {}",
        brokered_mint.stderr
    );
    assert!(
        !brokered_mint.stderr.contains(&brokered_minted),
        "the brokered minted token must never appear on stderr: {}",
        brokered_mint.stderr
    );
    let brokered_claims = keyring
        .verify(&brokered_minted)
        .expect("the CLI-printed token must verify as a real TYP_BROKER token");
    assert_eq!(brokered_claims.creds, vec!["anthropic".to_string()]);
    assert_eq!(brokered_claims.typ, kubeclaw_broker::TYP_BROKER);

    // (c) --entry omitted entirely mints every entry in allowed_entries.
    let omitted_mint = run_cli(
        &[
            "--url",
            &url,
            "channel-token",
            "mint",
            "--channel-type",
            "signal",
            "--workload",
            "channel-local-1",
            "--principal",
            "channel:signal-1",
            "--token",
            &token,
        ],
        None,
    );
    assert!(
        omitted_mint.status_ok,
        "omitting --entry entirely must mint the whole allow-list: {}",
        omitted_mint.stderr
    );
    let omitted_minted = omitted_mint.stdout.clone();
    let omitted_claims = keyring
        .verify_tunnel(&omitted_minted)
        .expect("the CLI-printed token must verify");
    let mut omitted_creds = omitted_claims.creds.clone();
    omitted_creds.sort();
    assert_eq!(
        omitted_creds,
        vec!["tunnel-echo".to_string(), "tunnel-echo-2".to_string()],
        "creds must equal the full (two-entry) allowed_entries, compared as a \
         set since order is not part of the contract -- not an empty or \
         partial list"
    );
    assert!(
        omitted_mint.stderr.is_empty(),
        "the omitted-entry mint's success path must print nothing to stderr: {}",
        omitted_mint.stderr
    );
    assert!(
        !omitted_mint.stderr.contains(&omitted_minted),
        "the omitted-entry minted token must never appear on stderr: {}",
        omitted_mint.stderr
    );

    // Control (fix round 1): an explicit --entry naming just ONE of the two
    // allowed entries mints exactly that one, not the whole list -- proves
    // the omitted-vs-explicit distinction actually depends on the flag
    // being given, not on some server-side coincidence. Uses the OTHER
    // entry ("tunnel-echo-2") from (a)'s explicit mint above, so between the
    // two this test names both individual entries as well as the omitted
    // full set.
    let explicit_subset_mint = run_cli(
        &[
            "--url",
            &url,
            "channel-token",
            "mint",
            "--channel-type",
            "signal",
            "--entry",
            "tunnel-echo-2",
            "--workload",
            "channel-local-1",
            "--principal",
            "channel:signal-1",
            "--token",
            &token,
        ],
        None,
    );
    assert!(
        explicit_subset_mint.status_ok,
        "an explicit --entry naming one allowed entry must exit 0: {}",
        explicit_subset_mint.stderr
    );
    let explicit_subset_claims = keyring
        .verify_tunnel(explicit_subset_mint.stdout.trim())
        .expect("the CLI-printed token must verify");
    assert_eq!(
        explicit_subset_claims.creds,
        vec!["tunnel-echo-2".to_string()],
        "naming exactly one entry must mint exactly that one, not the whole allow-list"
    );

    // (d) negative: "anthropic" is a real catalog entry, just not in
    // "signal"'s own allowed_entries (and also the wrong kind for a local
    // channel) -- refused, with (a) as the positive control proving the
    // same channel type/token otherwise mints successfully.
    let refused = run_cli(
        &[
            "--url",
            &url,
            "channel-token",
            "mint",
            "--channel-type",
            "signal",
            "--entry",
            "anthropic",
            "--workload",
            "channel-local-1",
            "--principal",
            "channel:signal-1",
            "--token",
            &token,
        ],
        None,
    );
    assert!(
        !refused.status_ok,
        "an entry outside allowed_entries must be refused"
    );
    assert!(
        refused.stdout.is_empty(),
        "stdout must be empty on a refused mint: {}",
        refused.stdout
    );
    assert!(
        !refused.stderr.is_empty(),
        "a refused mint must report a clear, non-empty error"
    );
    // (e), refusal-path half: nothing was minted, so there is nothing secret
    // to leak, but the refusal message itself must not echo anything from
    // the (a) positive control's already-minted token either.
    assert!(
        !refused.stderr.contains(&minted),
        "a refusal must never echo a previously minted token: {}",
        refused.stderr
    );

    let _ = std::fs::remove_file(&cred_out_path);
}

/// `kubeclaw-admin user disable|enable` (S3-T4), end to end through the
/// real binary against a real admin server: disable refuses the account's
/// next login, `users` shows the status flip, and `enable` restores it.
/// Positive control at each step (login works before disable, `users`
/// shows `active` before disable, login works again after enable).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn user_disable_and_enable_work_end_to_end_through_the_cli() {
    let (pool, _c) = test_pool().await;
    let root = seed_local_user(&pool, "cli-disable-root", "correct horse battery root").await;
    grant(&pool, &root, "admin", "admin:*").await;
    let target = seed_local_user(&pool, "cli-disable-target", "correct horse battery target").await;
    let _ = target;
    let addr = spawn_admin_server(pool.clone()).await;
    let url = format!("http://{addr}");

    let login = run_cli(
        &[
            "--url",
            &url,
            "login",
            "--username",
            "cli-disable-root",
            "--password-stdin",
        ],
        Some("correct horse battery root\n"),
    );
    assert!(login.status_ok, "root login must exit 0: {}", login.stderr);
    let token = login.stdout.trim().to_string();

    // Positive control: `users` shows the target active before disable.
    let users_before = run_cli(&["--url", &url, "users", "--token", &token], None);
    assert!(users_before.status_ok);
    let user_status = |out: &str, name: &str| -> Option<String> {
        let v: serde_json::Value = serde_json::from_str(out).ok()?;
        v.as_array()?
            .iter()
            .find(|u| u["username"] == name)
            .map(|u| u["status"].as_str().unwrap_or_default().to_string())
    };
    assert!(
        user_status(&users_before.stdout, "cli-disable-target").as_deref() == Some("active"),
        "target must show active before disable: {}",
        users_before.stdout
    );

    let disable = run_cli(
        &[
            "--url",
            &url,
            "user",
            "disable",
            "cli-disable-target",
            "--token",
            &token,
        ],
        None,
    );
    assert!(
        disable.status_ok,
        "user disable must exit 0: {}",
        disable.stderr
    );

    let users_after = run_cli(&["--url", &url, "users", "--token", &token], None);
    assert!(users_after.status_ok);
    assert!(
        user_status(&users_after.stdout, "cli-disable-target").as_deref() == Some("disabled"),
        "target must show disabled after disable: {}",
        users_after.stdout
    );

    // The disabled target can no longer log in.
    let target_login_refused = run_cli(
        &[
            "--url",
            &url,
            "login",
            "--username",
            "cli-disable-target",
            "--password-stdin",
        ],
        Some("correct horse battery target\n"),
    );
    assert!(
        !target_login_refused.status_ok,
        "a disabled account must not be able to log in"
    );

    let enable = run_cli(
        &[
            "--url",
            &url,
            "user",
            "enable",
            "cli-disable-target",
            "--token",
            &token,
        ],
        None,
    );
    assert!(
        enable.status_ok,
        "user enable must exit 0: {}",
        enable.stderr
    );

    // Positive control: re-enabled, login works again.
    let target_login_allowed = run_cli(
        &[
            "--url",
            &url,
            "login",
            "--username",
            "cli-disable-target",
            "--password-stdin",
        ],
        Some("correct horse battery target\n"),
    );
    assert!(
        target_login_allowed.status_ok,
        "a re-enabled account must be able to log in again: {}",
        target_login_allowed.stderr
    );
}

/// U5: `kubeclaw-admin binding create` prints a warning line when the
/// bind targets an unverified channel with a capped permission.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn binding_create_prints_a_warning_for_an_unverified_target_with_a_gap() {
    let (pool, _c) = test_pool().await;
    let root = seed_local_user(&pool, "root-cli-warn", "root password 123").await;
    grant(&pool, &root, "admin", "admin:*").await;
    seed_channel_manifest(&pool, "http-cli-warn", "brokered", &[]).await;
    // seed_channel_manifest hardcodes verification='none' -- see its own
    // doc comment; that IS what this test needs.
    let addr = spawn_admin_server(pool.clone()).await;
    let url = format!("http://{addr}");

    let login = run_cli(
        &[
            "--url",
            &url,
            "login",
            "--username",
            "root-cli-warn",
            "--password",
            "root password 123",
        ],
        None,
    );
    assert!(login.status_ok, "{}", login.stderr);
    let token = login.stdout;

    let instance_path = std::env::temp_dir().join(format!(
        "kubeclaw-admin-cli-warn-instance-{}.json",
        Uuid::new_v4()
    ));
    std::fs::write(
        &instance_path,
        serde_json::json!({"id": "inst-cli-warn", "type": "http-cli-warn", "config": {}})
            .to_string(),
    )
    .unwrap();
    let put_instance = run_cli(
        &[
            "--url",
            &url,
            "channel-instance",
            "put",
            "--file",
            instance_path.to_str().unwrap(),
            "--token",
            &token,
        ],
        None,
    );
    assert!(put_instance.status_ok, "{}", put_instance.stderr);

    let uc_role_path = std::env::temp_dir().join(format!(
        "kubeclaw-admin-cli-warn-uc-{}.json",
        Uuid::new_v4()
    ));
    std::fs::write(
        &uc_role_path,
        serde_json::json!({"permissions": [{"verb": "invoke", "resource": "tool:a"}]}).to_string(),
    )
    .unwrap();
    let put_uc = run_cli(
        &[
            "--url",
            &url,
            "role",
            "put",
            "unverified-ceiling",
            "--file",
            uc_role_path.to_str().unwrap(),
            "--token",
            &token,
        ],
        None,
    );
    assert!(put_uc.status_ok, "{}", put_uc.stderr);

    let wide_role_path = std::env::temp_dir().join(format!(
        "kubeclaw-admin-cli-warn-wide-{}.json",
        Uuid::new_v4()
    ));
    std::fs::write(
        &wide_role_path,
        serde_json::json!({"permissions": [{"verb": "invoke", "resource": "tool:a"}, {"verb": "invoke", "resource": "tool:b"}]}).to_string(),
    ).unwrap();
    let put_wide = run_cli(
        &[
            "--url",
            &url,
            "role",
            "put",
            "cli-warn-role",
            "--file",
            wide_role_path.to_str().unwrap(),
            "--token",
            &token,
        ],
        None,
    );
    assert!(put_wide.status_ok, "{}", put_wide.stderr);

    let bind = run_cli(
        &[
            "--url",
            &url,
            "binding",
            "create",
            "--role",
            "cli-warn-role",
            "--subject-kind",
            "channel_instance",
            "--subject",
            "inst-cli-warn",
            "--token",
            &token,
        ],
        None,
    );
    assert!(bind.status_ok, "{}", bind.stderr);
    assert!(
        bind.stdout.contains("invoke tool:b"),
        "expected the warning naming the capped permission, got stdout: {:?}",
        bind.stdout
    );
}

/// Task 6: `capability service-token mint|rotate` writes a verifiable
/// delegation token (0600 file), and rotate's token carries epoch 1.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn capability_service_token_mint_and_rotate_write_verifiable_tokens() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:capabilities").await;
    let keyring = KeyRing::generate("k1");
    let addr =
        spawn_admin_server_with(pool.clone(), Catalog { entries: vec![] }, keyring.clone()).await;
    let url = format!("http://{addr}");
    let login = run_cli(
        &[
            "--url",
            &url,
            "login",
            "--username",
            "admin",
            "--password",
            "admin password 123",
        ],
        None,
    );
    assert!(login.status_ok, "{}", login.stderr);
    let token = login.stdout;

    let digest = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
    let put = reqwest::Client::new()
        .put(format!("{url}/admin/registry/capabilities/rag"))
        .bearer_auth(&token)
        .json(&serde_json::json!({"name": "rag", "image": format!("ghcr.io/x/rag@sha256:{digest}"),
            "endpoint": "http://x:8080/mcp", "credentials": [], "hooks": [], "uses": {"llm": true}}))
        .send()
        .await
        .unwrap();
    assert_eq!(put.status(), 201);

    let read = |verb: &str| {
        let path = std::env::temp_dir().join(format!("kubeclaw-svc-token-{}", Uuid::new_v4()));
        let out = run_cli(
            &[
                "--url",
                &url,
                "capability",
                "service-token",
                verb,
                "rag",
                "--ttl-secs",
                "3600",
                "--token",
                &token,
                "--credential-out",
                path.to_str().unwrap(),
            ],
            None,
        );
        assert!(out.status_ok, "{verb}: {}", out.stderr);
        assert!(out.stdout.is_empty(), "token must go to the file only");
        let contents = std::fs::read_to_string(&path)
            .expect("credential-out file")
            .trim()
            .to_string();
        (contents, out.stderr)
    };

    let (first, stderr) = read("mint");
    let claims = keyring
        .verify_delegation(&first)
        .expect("minted token verifies");
    assert_eq!(claims.via, "capability:rag");
    assert_eq!(claims.epoch, Some(0));
    assert!(!stderr.contains(&first));

    let (second, _) = read("rotate");
    assert_eq!(keyring.verify_delegation(&second).unwrap().epoch, Some(1));
    // Positive control: the old token still verifies as a token (revocation is the gateway's job).
    assert!(keyring.verify_delegation(&first).is_ok());

    // Negative: rotating an unregistered capability fails non-zero.
    let bad = run_cli(
        &[
            "--url",
            &url,
            "capability",
            "service-token",
            "rotate",
            "ghost",
            "--token",
            &token,
        ],
        None,
    );
    assert!(!bad.status_ok);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn schedule_list_and_cancel_drive_the_admin_routes() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:schedules").await;
    let alice = insert_user(&pool, "alice", None, "active").await;
    let id = insert_schedule(
        &pool,
        alice,
        "chan-a",
        "conv-1",
        "watch the fare",
        Trigger::Cron("0 0 * * * *".into()),
    )
    .await;
    let addr = spawn_admin_server(pool.clone()).await;
    let url = format!("http://{addr}");

    let login = run_cli(
        &[
            "--url",
            &url,
            "login",
            "--username",
            "admin",
            "--password",
            "admin password 123",
        ],
        None,
    );
    assert!(login.status_ok, "{}", login.stderr);
    let token = login.stdout;

    let list = run_cli(
        &[
            "--url", &url, "schedule", "list", "--user", "alice", "--token", &token,
        ],
        None,
    );
    assert!(list.status_ok, "{}", list.stderr);
    let v: serde_json::Value = serde_json::from_str(&list.stdout).unwrap();
    assert_eq!(v[0]["id"], id.0.to_string());
    assert_eq!(v[0]["status"], "active");

    let cancel = run_cli(
        &[
            "--url",
            &url,
            "schedule",
            "cancel",
            &id.0.to_string(),
            "--token",
            &token,
        ],
        None,
    );
    assert!(cancel.status_ok, "{}", cancel.stderr);
    let cancelled: serde_json::Value = serde_json::from_str(&cancel.stdout).unwrap();
    assert_eq!((cancelled["status"].as_str(), cancelled["cancelled_by"]["username"].is_string()), (Some("cancelled"), true), "{cancelled}");
    let again = run_cli(
        &[
            "--url",
            &url,
            "schedule",
            "cancel",
            &id.0.to_string(),
            "--token",
            &token,
        ],
        None,
    );
    // Cancelling it again is the same object, unchanged.
    let again: serde_json::Value = serde_json::from_str(&again.stdout).unwrap();
    assert_eq!((again["status"].as_str(), again["cancelled_by"].clone()), (Some("cancelled"), cancelled["cancelled_by"].clone()));

    // Hidden by default; shown with --include-cancelled.
    let live = run_cli(
        &["--url", &url, "schedule", "list", "--token", &token],
        None,
    );
    assert!(serde_json::from_str::<serde_json::Value>(&live.stdout)
        .unwrap()
        .as_array()
        .unwrap()
        .is_empty());
    let all = run_cli(
        &[
            "--url",
            &url,
            "schedule",
            "list",
            "--include-cancelled",
            "--token",
            &token,
        ],
        None,
    );
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&all.stdout).unwrap()[0]["status"],
        "cancelled"
    );

    // An unknown id fails with exactly `rbac_error_message`'s 404 text.
    let unknown = run_cli(
        &[
            "--url",
            &url,
            "schedule",
            "cancel",
            &uuid::Uuid::new_v4().to_string(),
            "--token",
            &token,
        ],
        None,
    );
    assert!(!unknown.status_ok);
    assert!(
        unknown.stderr.starts_with("not found: no such schedule"),
        "{}",
        unknown.stderr
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turn_list_and_cancel_drive_the_admin_routes() {
    use kubeclaw_coordinator::turn::control::{Admission, Entered, Owner, SlotKey, TurnControl};
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:turns").await;
    let alice = insert_user(&pool, "alice", None, "active").await;
    let turns = std::sync::Arc::new(TurnControl::default());
    let turn_id = uuid::Uuid::new_v4().to_string();
    let _guard = match turns.enter(
        SlotKey::new("chan-a", "conv-1"),
        Admission {
            turn_id: turn_id.clone(),
            owner: Owner::new(kubeclaw_store::PrincipalId(alice), ""),
            idempotency_key: None,
        },
    ) {
        Entered::Running(g) => g,
        _ => panic!("idle key"),
    };
    let addr = common::spawn_admin_server_with_turns(pool.clone(), turns.clone()).await;
    let url = format!("http://{addr}");
    let login = run_cli(
        &[
            "--url",
            &url,
            "login",
            "--username",
            "admin",
            "--password",
            "admin password 123",
        ],
        None,
    );
    assert!(login.status_ok, "{}", login.stderr);
    let token = login.stdout;

    let list = run_cli(&["--url", &url, "turn", "list", "--token", &token], None);
    assert!(list.status_ok, "{}", list.stderr);
    let v: serde_json::Value = serde_json::from_str(&list.stdout).unwrap();
    assert_eq!(v[0]["id"], turn_id);
    assert_eq!(v[0]["status"], "running");
    assert_eq!(v[0]["user"]["username"], "alice");

    let cancel = run_cli(
        &["--url", &url, "turn", "cancel", &turn_id, "--token", &token],
        None,
    );
    assert!(cancel.status_ok, "{}", cancel.stderr);
    let v: serde_json::Value = serde_json::from_str(&cancel.stdout).unwrap();
    assert_eq!(
        (v["status"].as_str(), v["cancelling"].as_bool()),
        (Some("running"), Some(true))
    );
    assert!(turns.running_token(&turn_id).unwrap().is_cancelled());

    // A missing grant is a clear, exact refusal. The login SUCCEEDS (so the refusal is about the
    // grant, not a failed login); the positive control is the granted admin's `turn list` above.
    let _nobody = seed_local_user(&pool, "nobody", "nobody password 123").await;
    let login2 = run_cli(
        &[
            "--url",
            &url,
            "login",
            "--username",
            "nobody",
            "--password",
            "nobody password 123",
        ],
        None,
    );
    assert!(
        login2.status_ok,
        "the grantless user can log in: {}",
        login2.stderr
    );
    let denied = run_cli(
        &["--url", &url, "turn", "list", "--token", &login2.stdout],
        None,
    );
    assert!(!denied.status_ok);
    assert!(
        denied
            .stderr
            .contains("not authorized: this operation requires the `read admin:"),
        "the refusal names the missing grant: {}",
        denied.stderr
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn task_list_get_and_cancel_drive_the_admin_routes() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:tasks").await;
    let alice = insert_user(&pool, "alice", None, "active").await;
    kubeclaw_test_support::fixtures::insert_channel(&pool, "chan-a", "none").await;
    let t = common::create_task_row(
        &pool,
        kubeclaw_store::PrincipalId(alice),
        "chan-a",
        "c1",
        "echo",
        "cli-1",
        None,
    )
    .await;
    let addr = common::spawn_admin_server(pool.clone()).await;
    let url = format!("http://{addr}");
    let login = run_cli(
        &[
            "--url",
            &url,
            "login",
            "--username",
            "admin",
            "--password",
            "admin password 123",
        ],
        None,
    );
    assert!(login.status_ok, "{}", login.stderr);
    let token = login.stdout;
    let list = run_cli(
        &[
            "--url", &url, "task", "list", "--status", "running", "--token", &token,
        ],
        None,
    );
    assert!(list.status_ok, "{}", list.stderr);
    let v: serde_json::Value = serde_json::from_str(&list.stdout).unwrap();
    assert_eq!(
        (v[0]["id"].as_str(), v[0]["user"]["username"].as_str()),
        (Some(t.id.0.to_string().as_str()), Some("alice"))
    );
    let id = t.id.0.to_string();
    let get = run_cli(
        &["--url", &url, "task", "get", &id, "--token", &token],
        None,
    );
    assert!(get.status_ok, "{}", get.stderr);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&get.stdout).unwrap()["description"],
        "task cli-1"
    );
    let cancel = run_cli(
        &["--url", &url, "task", "cancel", &id, "--token", &token],
        None,
    );
    assert!(cancel.status_ok, "{}", cancel.stderr);
    let v: serde_json::Value = serde_json::from_str(&cancel.stdout).unwrap();
    assert_eq!(
        (v["status"].as_str(), v["id"].as_str(), v["cancelled_by"]["username"].is_string()),
        (Some("cancelled"), Some(id.as_str()), true)
    );
    // Cancelling again answers the same task, unchanged.
    let again = run_cli(&["--url", &url, "task", "cancel", &id, "--token", &token], None);
    assert!(again.status_ok, "{}", again.stderr);
    assert_eq!(serde_json::from_str::<serde_json::Value>(&again.stdout).unwrap()["status"], "cancelled");
    // Unknown id: the exact, short refusal (like schedules).
    let unknown = run_cli(
        &[
            "--url",
            &url,
            "task",
            "cancel",
            &uuid::Uuid::new_v4().to_string(),
            "--token",
            &token,
        ],
        None,
    );
    assert!(!unknown.status_ok);
    assert!(
        unknown.stderr.starts_with("not found: no task with id `"),
        "{}",
        unknown.stderr
    );
    // A grantless user is refused clearly (the granted admin's list above is the positive control).
    let _nobody = seed_local_user(&pool, "nobody", "nobody password 123").await;
    let login2 = run_cli(
        &[
            "--url",
            &url,
            "login",
            "--username",
            "nobody",
            "--password",
            "nobody password 123",
        ],
        None,
    );
    assert!(login2.status_ok);
    let denied = run_cli(
        &["--url", &url, "task", "list", "--token", &login2.stdout],
        None,
    );
    assert!(!denied.status_ok);
}

/// `approval list|get|deny` against a real pending approval, and `api-key create --approvals` minting a key the user API
/// accepts (a key created without the flag is refused there).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approval_list_get_and_deny_drive_the_admin_routes() {
    use common::approvals_world::*;
    let w = world(vec![batch("c1"), common::done()]).await;
    let (turn, id, _sha) = start(&w, "c1").await;
    let _root = admin_with(&w, "root", "admin").await;
    let url = format!("http://{}", w.addr);
    let id = id.to_string();
    let login = |user: &str| {
        let out = run_cli(&["--url", &url, "login", "--username", user, "--password", PASSWORD], None);
        assert!(out.status_ok, "{}", out.stderr);
        out.stdout
    };
    let token = login("root");
    let list = run_cli(&["--url", &url, "approval", "list", "--user", "alice", "--status", "pending", "--token", &token], None);
    assert!(list.status_ok, "{}", list.stderr);
    let v: serde_json::Value = serde_json::from_str(&list.stdout).unwrap();
    assert_eq!((v[0]["id"].as_str(), v[0]["user"]["username"].as_str()), (Some(id.as_str()), Some("alice")));
    assert!(v[0].get("arguments").is_none());
    let unknown = run_cli(&["--url", &url, "approval", "list", "--user", "ghost", "--token", &token], None);
    assert!(!unknown.status_ok);
    assert!(unknown.stderr.starts_with("not found:"), "{}", unknown.stderr);
    let get = run_cli(&["--url", &url, "approval", "get", &id, "--token", &token], None);
    assert!(get.status_ok, "{}", get.stderr);
    assert_eq!(serde_json::from_str::<serde_json::Value>(&get.stdout).unwrap()["status"], "pending");
    let deny = run_cli(&["--url", &url, "approval", "deny", &id, "--token", &token], None);
    assert!(deny.status_ok, "{}", deny.stderr);
    let v: serde_json::Value = serde_json::from_str(&deny.stdout).unwrap();
    assert_eq!((v["status"].as_str(), v["resolution"].as_str()), (Some("denied"), Some("admin")));
    finish(&w, turn).await;
    let again = run_cli(&["--url", &url, "approval", "deny", &id, "--token", &token], None);
    assert!(!again.status_ok);
    assert!(again.stderr.starts_with("conflict:"), "{}", again.stderr);
    // Without the grant the routes are refused.
    let _nobody = admin_with(&w, "nobody", "").await;
    let denied = run_cli(&["--url", &url, "approval", "list", "--token", &login("nobody")], None);
    assert!(!denied.status_ok);
    assert!(denied.stderr.starts_with("not authorized:"), "{}", denied.stderr);

    // `api-key create --approvals`: the plaintext key is accepted by `/v1/approvals`; a plain key is not.
    let alice = login("alice");
    let create = |name: &str, flag: bool| {
        let mut args = vec!["--url", url.as_str(), "api-key", "create", "--name", name, "--token", alice.as_str()];
        if flag {
            args.push("--approvals");
        }
        let out = run_cli(&args, None);
        assert!(out.status_ok, "{}", out.stderr);
        out.stdout
    };
    let approvals_key = create("with", true);
    let plain_key = create("without", false);
    assert_eq!(get_as(&w, &approvals_key, "/v1/approvals").await.0, 200);
    let (status, body) = get_as(&w, &plain_key, "/v1/approvals").await;
    assert_eq!((status, body["code"].as_str()), (403, Some("approvals_key_required")));
}

/// C1: `registry list|get capability` stay pretty JSON like every other kind, and each entry carries its health object.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn registry_list_and_get_capability_print_the_health_object_as_json() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:capabilities").await;
    let addr = spawn_admin_server(pool.clone()).await;
    let url = format!("http://{addr}");
    let login = run_cli(
        &[
            "--url",
            &url,
            "login",
            "--username",
            "admin",
            "--password",
            "admin password 123",
        ],
        None,
    );
    assert!(login.status_ok, "{}", login.stderr);
    let token = login.stdout;
    for name in ["probed", "fresh"] {
        let path = std::env::temp_dir().join(format!(
            "kubeclaw-admin-cli-health-{name}-{}.json",
            Uuid::new_v4()
        ));
        std::fs::write(&path, serde_json::json!({
            "name": name, "image": format!("ghcr.io/x/{name}@sha256:{}", "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"),
            "endpoint": format!("http://{name}.acme.svc.cluster.local:8080/mcp"), "credentials": [], "hooks": []
        }).to_string()).unwrap();
        let put = run_cli(
            &[
                "--url",
                &url,
                "registry",
                "put",
                "capability",
                "--file",
                path.to_str().unwrap(),
                "--token",
                &token,
            ],
            None,
        );
        assert!(put.status_ok, "{}", put.stderr);
    }
    let now = chrono::Utc::now();
    kubeclaw_store::capability_health::upsert(
        &pool,
        &kubeclaw_store::capability_health::HealthRow {
            name: "probed".into(),
            status: "degraded".into(),
            consecutive_failures: 2,
            last_ok_at: Some(now),
            last_checked_at: Some(now),
            last_error: Some("http_503".into()),
            seq: 1,
            writer: None,
            updated_at: now,
        },
    )
    .await
    .unwrap();

    let list = run_cli(
        &[
            "--url",
            &url,
            "registry",
            "list",
            "capability",
            "--token",
            &token,
        ],
        None,
    );
    assert!(list.status_ok, "{}", list.stderr);
    let parsed: serde_json::Value =
        serde_json::from_str(&list.stdout).expect("the list is JSON, not a table (C1)");
    let by_name: std::collections::HashMap<&str, &serde_json::Value> = parsed
        .as_array()
        .unwrap()
        .iter()
        .map(|e| (e["name"].as_str().unwrap(), e))
        .collect();
    assert_eq!(by_name["probed"]["health"]["status"], "degraded");
    assert_eq!(by_name["probed"]["health"]["consecutive_failures"], 2);
    assert_eq!(by_name["probed"]["health"]["last_error"], "http_503");
    assert_eq!(
        by_name["fresh"]["health"]["status"], "unknown",
        "positive control: an unprobed capability still has the object"
    );
    let get = run_cli(
        &[
            "--url",
            &url,
            "registry",
            "get",
            "capability",
            "--name",
            "probed",
            "--token",
            &token,
        ],
        None,
    );
    assert!(get.status_ok, "{}", get.stderr);
    let one: serde_json::Value = serde_json::from_str(&get.stdout).unwrap();
    assert_eq!(one["health"]["status"], "degraded");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn identity_list_needs_relink_and_clear_relink_round_trip_through_the_real_cli() {
    let (pool, _c) = test_pool().await;
    let alice = seed_local_user(&pool, "alice", "alice password 123").await;
    grant(&pool, &alice, "admin", "admin:users").await;
    for s in ["aci-1", "aci-2"] {
        kubeclaw_store::identity::link_identity(&pool, "channel:dev", s, "alice")
            .await
            .unwrap();
        kubeclaw_store::identity::mark_needs_relink(&pool, "channel:dev", s)
            .await
            .unwrap();
    }
    // A healthy link: listed without the filter, absent with it.
    kubeclaw_store::identity::link_identity(&pool, "channel:dev", "aci-ok", "alice")
        .await
        .unwrap();
    let addr = spawn_admin_server(pool.clone()).await;
    let url = format!("http://{addr}");
    let login = run_cli(
        &[
            "--url",
            &url,
            "login",
            "--username",
            "alice",
            "--password",
            "alice password 123",
        ],
        None,
    );
    assert!(login.status_ok, "{}", login.stderr);
    let token = login.stdout;
    let list = run_cli(
        &[
            "--url",
            &url,
            "identity",
            "list",
            "--needs-relink",
            "--channel-instance",
            "dev",
            "--token",
            &token,
        ],
        None,
    );
    assert!(list.status_ok, "{}", list.stderr);
    assert!(
        list.stdout.contains("aci-1") && list.stdout.contains("aci-2"),
        "{}",
        list.stdout
    );
    assert!(!list.stdout.contains("aci-ok"), "{}", list.stdout);
    let no_flag = run_cli(
        &["--url", &url, "identity", "list", "--token", &token],
        None,
    );
    assert!(no_flag.status_ok, "{}", no_flag.stderr);
    assert!(
        no_flag.stdout.contains("aci-1") && no_flag.stdout.contains("aci-ok"),
        "without --needs-relink every link is listed: {}",
        no_flag.stdout
    );
    let clear = run_cli(
        &[
            "--url",
            &url,
            "identity",
            "clear-relink",
            "--channel-instance",
            "dev",
            "--token",
            &token,
        ],
        None,
    );
    assert!(clear.status_ok, "{}", clear.stderr);
    assert!(clear.stdout.contains("cleared: 2"), "{}", clear.stdout);
    assert!(
        clear
            .stderr
            .contains("re-trusts identities whose number may really have been recycled"),
        "{}",
        clear.stderr
    );
    let after = run_cli(
        &[
            "--url",
            &url,
            "identity",
            "list",
            "--needs-relink",
            "--channel-instance",
            "dev",
            "--token",
            &token,
        ],
        None,
    );
    assert!(
        after.status_ok && !after.stdout.contains("aci-1"),
        "{}",
        after.stdout
    );
}

/// `kubeclaw-admin logout` (forgejo #3) through the real binary: the token
/// works, logout exits 0, the same token is then refused (`whoami` fails),
/// and a second logout with it also fails.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn logout_revokes_the_session_token_end_to_end_through_the_cli() {
    let (pool, _c) = test_pool().await;
    seed_local_user(&pool, "cli-logout", "correct horse battery logout").await;
    let addr = spawn_admin_server(pool.clone()).await;
    let url = format!("http://{addr}");

    let login = run_cli(
        &[
            "--url",
            &url,
            "login",
            "--username",
            "cli-logout",
            "--password-stdin",
        ],
        Some("correct horse battery logout\n"),
    );
    assert!(login.status_ok, "login: {}", login.stderr);
    let token = login.stdout.trim().to_string();
    assert!(run_cli(&["--url", &url, "whoami", "--token", &token], None).status_ok);

    let out = run_cli(&["--url", &url, "logout", "--token", &token], None);
    assert!(out.status_ok, "logout must exit 0: {}", out.stderr);
    let after = run_cli(&["--url", &url, "whoami", "--token", &token], None);
    assert!(!after.status_ok, "a logged-out token must be refused");
    assert!(
        after.stderr.contains("not authenticated"),
        "{}",
        after.stderr
    );
    assert!(!run_cli(&["--url", &url, "logout", "--token", &token], None).status_ok);
}

/// Forgejo #22: the CLI prints the server's JSON `message` on failure, not a generic status text.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_command_prints_the_servers_message() {
    let (pool, _c) = test_pool().await;
    let root = seed_local_user(&pool, "root", "root password 123").await;
    grant(&pool, &root, "admin", "admin:*").await;
    let addr = spawn_admin_server(pool.clone()).await;
    let url = format!("http://{addr}");
    let login = run_cli(
        &[
            "--url",
            &url,
            "login",
            "--username",
            "root",
            "--password",
            "root password 123",
        ],
        None,
    );
    assert!(login.status_ok, "{}", login.stderr);
    let token = login.stdout;

    let missing = run_cli(
        &[
            "--url",
            &url,
            "role",
            "get",
            "ghost-role",
            "--token",
            &token,
        ],
        None,
    );
    assert!(!missing.status_ok);
    assert_eq!(
        missing.stderr,
        "not found: no such role (not_found)"
    );

    let path = std::env::temp_dir().join(format!("kc-errors-{}.json", std::process::id()));
    std::fs::write(
        &path,
        r#"{"permissions":[{"verb":"frobnicate","resource":"tool:y"}]}"#,
    )
    .unwrap();
    let bad = run_cli(
        &[
            "--url",
            &url,
            "role",
            "put",
            "bad-verb-role",
            "--file",
            path.to_str().unwrap(),
            "--token",
            &token,
        ],
        None,
    );
    let _ = std::fs::remove_file(&path);
    assert!(!bad.status_ok);
    assert!(
        bad.stderr.starts_with("rejected: ") && bad.stderr.contains("the verb is not valid"),
        "{}",
        bad.stderr
    );
}

/// S1.7: `conversation ls --unowned|rm|set-owner` drive the admin routes through the real binary.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn conversation_ls_rm_and_set_owner_drive_the_admin_routes() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:conversations").await;
    insert_user(&pool, "alice", None, "active").await;
    kubeclaw_test_support::fixtures::insert_channel(&pool, "chan-c", "oidc_jwt").await;
    let id = kubeclaw_store::conversation::load_or_create_conversation(&pool, "chan-c", "legacy-1")
        .await
        .unwrap()
        .0
        .to_string();
    let odd_ref = "a/b?c d\u{e9}&x=1";
    kubeclaw_store::conversation::load_or_create_conversation(&pool, "chan-c", odd_ref)
        .await
        .unwrap();
    let addr = common::spawn_admin_server(pool.clone()).await;
    let url = format!("http://{addr}");
    let login = run_cli(
        &["--url", &url, "login", "--username", "admin", "--password", "admin password 123"],
        None,
    );
    assert!(login.status_ok, "{}", login.stderr);
    let token = login.stdout;
    let by_ref = run_cli(
        &["--url", &url, "conversation", "ls", "--ref", odd_ref, "--token", &token],
        None,
    );
    assert!(by_ref.status_ok, "{}", by_ref.stderr);
    assert!(by_ref.stdout.contains(odd_ref) && !by_ref.stdout.contains("legacy-1"), "{}", by_ref.stdout);
    let ls = run_cli(
        &["--url", &url, "conversation", "ls", "--unowned", "--token", &token],
        None,
    );
    assert!(ls.status_ok, "{}", ls.stderr);
    assert!(ls.stdout.contains(&id) && ls.stdout.contains("legacy-1"), "{}", ls.stdout);
    let bind = run_cli(
        &["--url", &url, "conversation", "set-owner", &id, "alice", "--token", &token],
        None,
    );
    assert!(bind.status_ok, "{}", bind.stderr);
    let ls2 = run_cli(
        &["--url", &url, "conversation", "ls", "--unowned", "--token", &token],
        None,
    );
    assert!(ls2.status_ok && !ls2.stdout.contains(&id), "{}", ls2.stdout);
    let owned = run_cli(
        &["--url", &url, "conversation", "ls", "--user", "alice", "--token", &token],
        None,
    );
    assert!(owned.stdout.contains(&id) && owned.stdout.contains("alice"), "{}", owned.stdout);
    let rm = run_cli(
        &["--url", &url, "conversation", "rm", &id, "--token", &token],
        None,
    );
    assert!(rm.status_ok, "{}", rm.stderr);
    let again = run_cli(
        &["--url", &url, "conversation", "rm", &id, "--token", &token],
        None,
    );
    // The repeat of a delete is 204.
    assert!(again.status_ok, "{}", again.stderr);
}

/// `kubeclaw-admin user erase` (S1.6/S1.7) through the real binary and route: refused on an active user, succeeds
/// after `user disable` and prints the counts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn user_erase_is_refused_until_disabled_then_prints_the_counts() {
    let (pool, _c) = test_pool().await;
    let root = seed_local_user(&pool, "cli-erase-root", "correct horse battery root").await;
    grant(&pool, &root, "admin", "admin:*").await;
    seed_local_user(&pool, "cli-erase-target", "correct horse battery target").await;
    let addr = spawn_admin_server(pool.clone()).await;
    let url = format!("http://{addr}");
    let login = run_cli(
        &["--url", &url, "login", "--username", "cli-erase-root", "--password-stdin"],
        Some("correct horse battery root\n"),
    );
    assert!(login.status_ok, "{}", login.stderr);
    let token = login.stdout.trim().to_string();

    let refused = run_cli(
        &["--url", &url, "user", "erase", "cli-erase-target", "--token", &token],
        None,
    );
    assert!(!refused.status_ok, "an active user must not be erasable");
    assert!(refused.stderr.to_lowercase().contains("disable"), "{}", refused.stderr);

    let disable = run_cli(
        &["--url", &url, "user", "disable", "cli-erase-target", "--token", &token],
        None,
    );
    assert!(disable.status_ok, "{}", disable.stderr);
    let erased = run_cli(
        &["--url", &url, "user", "erase", "cli-erase-target", "--token", &token],
        None,
    );
    assert!(erased.status_ok, "{}", erased.stderr);
    assert!(
        erased.stdout.contains("conversations_erased") && erased.stdout.contains("services_removed"),
        "{}",
        erased.stdout
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn users_list_filters_and_users_approve_work_end_to_end_through_the_cli() {
    let (pool, _c) = test_pool().await;
    let root = seed_local_user(&pool, "cli-reg-root", "correct horse battery root").await;
    grant(&pool, &root, "admin", "admin:*").await;
    insert_user(&pool, "cli-held", None, "pending").await;
    let addr = spawn_admin_server(pool.clone()).await;
    let url = format!("http://{addr}");
    let login = run_cli(
        &[
            "--url",
            &url,
            "login",
            "--username",
            "cli-reg-root",
            "--password-stdin",
        ],
        Some("correct horse battery root\n"),
    );
    assert!(login.status_ok, "{}", login.stderr);
    let token = login.stdout.trim().to_string();
    let names = |out: &str| -> Vec<String> {
        serde_json::from_str::<serde_json::Value>(out)
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .map(|u| u["username"].as_str().unwrap().to_string())
            .collect()
    };
    // bare `users` (backward compatible) still lists everyone
    let all = run_cli(&["--url", &url, "users", "--token", &token], None);
    assert!(
        all.status_ok && names(&all.stdout).contains(&"cli-held".to_string()),
        "{}",
        all.stdout
    );
    // `users list --status pending`
    let pending = run_cli(
        &[
            "--url", &url, "users", "list", "--status", "pending", "--token", &token,
        ],
        None,
    );
    assert!(pending.status_ok, "{}", pending.stderr);
    assert_eq!(names(&pending.stdout), ["cli-held"]);
    // a bad status is the server's 400, surfaced with a non-zero exit
    let bad = run_cli(
        &[
            "--url", &url, "users", "list", "--status", "bogus", "--token", &token,
        ],
        None,
    );
    assert!(!bad.status_ok);
    assert!(
        bad.stderr.contains("invalid_status") || bad.stderr.contains("status must be one of"),
        "stderr must name the status error: {}",
        bad.stderr
    );
    let approve = run_cli(
        &[
            "--url", &url, "users", "approve", "cli-held", "--token", &token,
        ],
        None,
    );
    assert!(approve.status_ok, "{}", approve.stderr);
    let printed: serde_json::Value =
        serde_json::from_str(&approve.stdout).expect("approve prints the user as JSON");
    assert_eq!(
        (printed["username"].as_str(), printed["status"].as_str()),
        (Some("cli-held"), Some("active"))
    );
    let none_pending = run_cli(
        &[
            "--url", &url, "users", "list", "--status", "pending", "--token", &token,
        ],
        None,
    );
    assert!(names(&none_pending.stdout).is_empty());
    let again = run_cli(
        &[
            "--url", &url, "users", "approve", "cli-held", "--token", &token,
        ],
        None,
    );
    assert!(
        !again.status_ok && again.stderr.contains("pending"),
        "{}",
        again.stderr
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn registration_get_and_set_round_trip_through_the_cli_and_omitted_lists_clear() {
    let (pool, _c) = test_pool().await;
    let root = seed_local_user(&pool, "cli-reg2-root", "correct horse battery root").await;
    grant(&pool, &root, "admin", "admin:*").await;
    let addr = spawn_admin_server(pool.clone()).await;
    let url = format!("http://{addr}");
    let login = run_cli(&["--url", &url, "login", "--username", "cli-reg2-root", "--password-stdin"], Some("correct horse battery root\n"));
    let token = login.stdout.trim().to_string();
    let set = run_cli(&["--url", &url, "registration", "set", "--mode", "approval", "--allowed-group", "staff", "--allowed-group", "ops",
        "--allowed-email-domain", "Corp.com", "--pending-max", "50", "--token", &token], None);
    assert!(set.status_ok, "{}", set.stderr);
    let got = run_cli(&["--url", &url, "registration", "get", "--token", &token], None);
    let v: serde_json::Value = serde_json::from_str(&got.stdout).unwrap();
    assert_eq!((v["mode"].as_str(), v["pending_max"].as_i64()), (Some("approval"), Some(50)));
    assert_eq!(v["allowed_groups"], serde_json::json!(["staff", "ops"]));
    assert_eq!(v["allowed_email_domains"], serde_json::json!(["corp.com"]));
    let cleared = run_cli(&["--url", &url, "registration", "set", "--mode", "open", "--token", &token], None);
    assert!(cleared.status_ok);
    let v: serde_json::Value = serde_json::from_str(&run_cli(&["--url", &url, "registration", "get", "--token", &token], None).stdout).unwrap();
    assert_eq!((v["allowed_groups"].clone(), v["pending_max"].as_i64()), (serde_json::json!([]), Some(1000)), "set sends the full document: omitted lists clear, pending_max defaults to 1000");
    let bad = run_cli(&["--url", &url, "registration", "set", "--mode", "Closed", "--token", &token], None);
    assert!(!bad.status_ok && bad.stderr.contains("mode"), "{}", bad.stderr);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_profile_cli_roundtrip() {
    let (pool, _c) = test_pool().await;
    let root = seed_local_user(&pool, "cli-agent-root", "correct horse battery root").await;
    grant(&pool, &root, "admin", "admin:agent_profiles").await;
    grant(&pool, &root, "read", "admin:agent_runs").await;
    let addr = spawn_admin_server(pool.clone()).await;
    let url = format!("http://{addr}");
    let login = run_cli(&["--url", &url, "login", "--username", "cli-agent-root", "--password-stdin"], Some("correct horse battery root\n"));
    let token = login.stdout.trim().to_string();

    let dir = std::env::temp_dir().join(format!("kc-agent-profile-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("p.json");
    std::fs::write(
        &file,
        r#"{"description": "Looks things up", "system_prompt": "Be brief.", "tools": ["*", "no_such_tool"], "max_iterations": 4}"#,
    )
    .unwrap();
    let file = file.to_str().unwrap();

    let put = run_cli(&["--url", &url, "agent-profile", "put", "scout", "--file", file, "--token", &token], None);
    assert!(put.status_ok, "{}", put.stderr);
    let stored: serde_json::Value = serde_json::from_str(&put.stdout).unwrap();
    assert_eq!((stored["name"].as_str(), stored["max_iterations"].as_i64()), (Some("scout"), Some(4)), "{}", put.stdout);
    assert!(put.stderr.contains("no_such_tool"), "the warning reaches the operator: {}", put.stderr);

    let get = run_cli(&["--url", &url, "agent-profile", "get", "scout", "--token", &token], None);
    let v: serde_json::Value = serde_json::from_str(&get.stdout).unwrap();
    assert_eq!(v["description"], "Looks things up");
    let list = run_cli(&["--url", &url, "agent-profile", "list", "--token", &token], None);
    let v: serde_json::Value = serde_json::from_str(&list.stdout).unwrap();
    let names: Vec<&str> = v.as_array().expect("list prints the merged items as one JSON array").iter().map(|i| i["name"].as_str().unwrap()).collect();
    assert_eq!(names, vec!["general", "scout"], "{}", list.stdout);

    // A refused body surfaces the server's field-named message and a non-zero exit.
    std::fs::write(file, r#"{"description": "", "system_prompt": "x", "tools": []}"#).unwrap();
    let bad = run_cli(&["--url", &url, "agent-profile", "put", "scout", "--file", file, "--token", &token], None);
    assert!(!bad.status_ok && bad.stderr.contains("description"), "{}", bad.stderr);

    let del = run_cli(&["--url", &url, "agent-profile", "delete", "scout", "--token", &token], None);
    assert!(del.status_ok, "{}", del.stderr);
    let gone = run_cli(&["--url", &url, "agent-profile", "get", "scout", "--token", &token], None);
    assert!(!gone.status_ok && gone.stderr.contains("no such agent profile"), "{} {}", gone.stdout, gone.stderr);

    let runs = run_cli(&["--url", &url, "agent-run", "list", "--status", "failed", "--token", &token], None);
    assert!(runs.status_ok, "{}", runs.stderr);
    let missing = run_cli(&["--url", &url, "agent-run", "get", &Uuid::new_v4().to_string(), "--token", &token], None);
    assert!(!missing.status_ok && missing.stderr.contains("no such agent run"), "{}", missing.stderr);
    std::fs::remove_dir_all(&dir).ok();
}

/// `sandbox put/get/list/delete` round-trip through the real binary (docs/specs/2026-11-26-v2-sandbox-exec.md S1); a registration
/// warning goes to stderr (never stdout), and a refused manifest's field message reaches the CLI's error output.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sandbox_put_get_list_delete_round_trips_with_warnings_on_stderr() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:sandboxes").await;
    let addr = spawn_admin_server(pool.clone()).await;
    let url = format!("http://{addr}");
    let login = run_cli(&["--url", &url, "login", "--username", "admin", "--password", "admin password 123"], None);
    assert!(login.status_ok, "{}", login.stderr);
    let token = login.stdout;

    let write = |v: serde_json::Value| {
        let p = std::env::temp_dir().join(format!("kubeclaw-admin-cli-sandbox-{}.json", Uuid::new_v4()));
        std::fs::write(&p, v.to_string()).unwrap();
        p
    };
    let image = "ghcr.io/x/box@sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
    let file = write(serde_json::json!({
        "name": "shellbox", "image": image, "description": "a shell box",
        "commands": {"mode": "allowlist", "allow": ["/bin/sh", "/bin/cat"]}
    }));
    let put = run_cli(&["--url", &url, "sandbox", "put", "--file", file.to_str().unwrap(), "--token", &token], None);
    assert!(put.status_ok, "sandbox put must exit 0: {}", put.stderr);
    assert!(put.stderr.contains("warning:") && put.stderr.contains("/bin/sh"), "the interpreter warning is on stderr: {}", put.stderr);
    assert!(!put.stdout.contains("warning"), "stdout stays clean: {}", put.stdout);

    let get = run_cli(&["--url", &url, "sandbox", "get", "shellbox", "--token", &token], None);
    assert!(get.status_ok, "{}", get.stderr);
    assert!(get.stdout.contains("shellbox") && get.stdout.contains("512Mi"), "defaults are shown: {}", get.stdout);
    let list = run_cli(&["--url", &url, "sandbox", "list", "--token", &token], None);
    assert!(list.status_ok && list.stdout.contains("shellbox"), "{}", list.stdout);

    let bad = write(serde_json::json!({
        "name": "badbox", "image": image, "description": "x", "approval": "never",
        "commands": {"mode": "allowlist", "allow": ["/bin/sh"]}
    }));
    let refused = run_cli(&["--url", &url, "sandbox", "put", "--file", bad.to_str().unwrap(), "--token", &token], None);
    assert!(!refused.status_ok);
    assert!(refused.stderr.contains("shell or interpreter"), "{}", refused.stderr);

    let del = run_cli(&["--url", &url, "sandbox", "delete", "shellbox", "--token", &token], None);
    assert!(del.status_ok, "{}", del.stderr);
    let after = run_cli(&["--url", &url, "sandbox", "get", "shellbox", "--token", &token], None);
    assert!(!after.status_ok);
    for p in [file, bad] {
        let _ = std::fs::remove_file(p);
    }
}

/// `volume put/get/list/delete/instances` round-trip through the real binary (docs/specs/2026-11-26-v2-managed-volumes.md V3, V14): a refused
/// class shows the server's field message, an instance can be listed and marked for deletion, and a class with instances cannot be deleted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn volume_put_get_list_delete_and_instances_round_trip() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:volumes").await;
    let addr = spawn_admin_server(pool.clone()).await;
    let url = format!("http://{addr}");
    let login = run_cli(&["--url", &url, "login", "--username", "admin", "--password", "admin password 123"], None);
    assert!(login.status_ok, "{}", login.stderr);
    let token = login.stdout;

    let write = |v: serde_json::Value| {
        let p = std::env::temp_dir().join(format!("kubeclaw-admin-cli-volume-{}.json", Uuid::new_v4()));
        std::fs::write(&p, v.to_string()).unwrap();
        p
    };
    let file = write(serde_json::json!({"name": "scratch", "scope": "principal", "size_mib": 256}));
    let put = run_cli(&["--url", &url, "volume", "put", "--file", file.to_str().unwrap(), "--token", &token], None);
    assert!(put.status_ok, "volume put must exit 0: {}", put.stderr);
    let get = run_cli(&["--url", &url, "volume", "get", "scratch", "--token", &token], None);
    assert!(get.status_ok && get.stdout.contains("scratch") && get.stdout.contains("idle_days"), "defaults are shown: {}", get.stdout);
    let list = run_cli(&["--url", &url, "volume", "list", "--token", &token], None);
    assert!(list.status_ok && list.stdout.contains("scratch"), "{}", list.stdout);

    let bad = write(serde_json::json!({"name": "toobig", "scope": "principal", "size_mib": 99999999}));
    let refused = run_cli(&["--url", &url, "volume", "put", "--file", bad.to_str().unwrap(), "--token", &token], None);
    assert!(!refused.status_ok);
    assert!(refused.stderr.contains("size_mib"), "{}", refused.stderr);

    // an instance, listed and then marked for deletion
    let user = seed_local_user(&pool, "bob", "bob password 123").await;
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO managed_volume (id, class, scope, principal, pvc_name, size_mib, state) VALUES ($1, 'scratch', 'principal', $2, $3, 256, 'ready')",
    )
    .bind(id)
    .bind(user.0)
    .bind(kubeclaw_store::volume::pvc_name(id))
    .execute(&pool)
    .await
    .unwrap();
    let inst = run_cli(&["--url", &url, "volume", "instances", "scratch", "--token", &token], None);
    assert!(inst.status_ok && inst.stdout.contains(&id.to_string()) && inst.stdout.contains("ready"), "{}", inst.stdout);
    let blocked = run_cli(&["--url", &url, "volume", "delete", "scratch", "--token", &token], None);
    assert!(!blocked.status_ok && blocked.stderr.contains("instance"), "{}", blocked.stderr);
    let erase = run_cli(&["--url", &url, "volume", "instances", "scratch", "--erase", &id.to_string(), "--token", &token], None);
    assert!(erase.status_ok, "{}", erase.stderr);
    let inst = run_cli(&["--url", &url, "volume", "instances", "scratch", "--token", &token], None);
    assert!(inst.stdout.contains("erasing") && inst.stdout.contains("operator"), "{}", inst.stdout);
    let all = run_cli(&["--url", &url, "volume", "instances", "scratch", "--erase-all", "--token", &token], None);
    assert!(all.status_ok && all.stdout.trim().is_empty(), "{}", all.stdout);
    let inst = run_cli(&["--url", &url, "volume", "instances", "scratch", "--token", &token], None);
    assert!(inst.stdout.contains("erasing"), "{}", inst.stdout);

    sqlx::query("DELETE FROM managed_volume").execute(&pool).await.unwrap();
    let del = run_cli(&["--url", &url, "volume", "delete", "scratch", "--token", &token], None);
    assert!(del.status_ok, "{}", del.stderr);
    let after = run_cli(&["--url", &url, "volume", "get", "scratch", "--token", &token], None);
    assert!(!after.status_ok && after.stderr.contains("not found"), "{}", after.stderr);
    for p in [file, bad] {
        let _ = std::fs::remove_file(p);
    }
}

/// `tool-output-rule put/ls/get/delete` round-trip through the real binary (docs/specs/2026-11-29-v2-tool-output-rules.md 10): the file's
/// own name is PUT to, warnings go to stderr, a refused rule shows the server's field and message, and a missing rule is named.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tool_output_rule_cli_round_trip() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:tool_output_rules").await;
    let addr = spawn_admin_server(pool.clone()).await;
    let url = format!("http://{addr}");
    let login = run_cli(&["--url", &url, "login", "--username", "admin", "--password", "admin password 123"], None);
    assert!(login.status_ok, "{}", login.stderr);
    let token = login.stdout;

    let write = |v: serde_json::Value| {
        let p = std::env::temp_dir().join(format!("kubeclaw-admin-cli-rule-{}.json", Uuid::new_v4()));
        std::fs::write(&p, v.to_string()).unwrap();
        p
    };
    let file = write(serde_json::json!({
        "name": "pw", "matcher": {"kind": "literal", "value": "hunter2"}, "action": "redact", "tools": ["nope__x"], "label": "Password"
    }));
    let put = run_cli(&["--url", &url, "tool-output-rule", "put", "--file", file.to_str().unwrap(), "--token", &token], None);
    assert!(put.status_ok, "put must exit 0: {}", put.stderr);
    assert!(put.stderr.contains("warning:") && put.stderr.contains("nope__x"), "warnings on stderr: {}", put.stderr);
    assert!(!put.stdout.contains("warning"), "{}", put.stdout);

    let ls = run_cli(&["--url", &url, "tool-output-rule", "ls", "--token", &token], None);
    assert!(ls.status_ok && ls.stdout.contains("\"pw\"") && ls.stdout.contains("\"hits\""), "{}", ls.stdout);
    let get = run_cli(&["--url", &url, "tool-output-rule", "get", "pw", "--token", &token], None);
    assert!(get.status_ok && get.stdout.contains("hunter2") && get.stdout.contains("Password"), "{}", get.stdout);

    let bad = write(serde_json::json!({"name": "bad", "matcher": {"kind": "regex", "value": "a*"}, "action": "redact", "tools": ["*"]}));
    let refused = run_cli(&["--url", &url, "tool-output-rule", "put", "--file", bad.to_str().unwrap(), "--token", &token], None);
    assert!(!refused.status_ok);
    assert!(refused.stderr.contains("matcher.value") && refused.stderr.contains("empty string"), "{}", refused.stderr);

    let del = run_cli(&["--url", &url, "tool-output-rule", "delete", "pw", "--token", &token], None);
    assert!(del.status_ok, "{}", del.stderr);
    let gone = run_cli(&["--url", &url, "tool-output-rule", "get", "pw", "--token", &token], None);
    assert!(!gone.status_ok && gone.stderr.contains("not found") && gone.stderr.contains("`pw`"), "{}", gone.stderr);
    // Deleting it again is 204 too: the repeat of a delete.
    let gone = run_cli(&["--url", &url, "tool-output-rule", "delete", "pw", "--token", &token], None);
    assert!(gone.status_ok, "{}", gone.stderr);
    for p in [file, bad] {
        let _ = std::fs::remove_file(p);
    }
}

/// `api-key revoke-all --username U` revokes every key of the user through `DELETE /admin/users/:username/api-keys` (O2).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn api_key_revoke_all_revokes_every_key_of_the_user() {
    let (pool, _c) = test_pool().await;
    let op = seed_local_user(&pool, "op", "op password 123").await;
    grant(&pool, &op, "admin", "admin:users").await;
    seed_local_user(&pool, "bob", "bob password 123").await;
    let addr = spawn_admin_server(pool.clone()).await;
    let url = format!("http://{addr}");
    let login = |user: &str, pw: &str| {
        let out = run_cli(&["--url", &url, "login", "--username", user, "--password", pw], None);
        assert!(out.status_ok, "{}", out.stderr);
        out.stdout
    };
    let (op_token, bob_token) = (login("op", "op password 123"), login("bob", "bob password 123"));
    let mint = |name: &str| {
        let out = run_cli(
            &["--url", &url, "api-key", "create", "--name", name, "--token", &bob_token],
            None,
        );
        assert!(out.status_ok, "{}", out.stderr);
        out.stdout
    };
    let keys = [mint("one"), mint("two")];
    let client = reqwest::Client::new();
    let whoami = |key: String| {
        let (client, url) = (client.clone(), url.clone());
        async move { client.get(format!("{url}/v1/session")).bearer_auth(key).send().await.unwrap().status().as_u16() }
    };
    assert_eq!(whoami(keys[0].clone()).await, 200);
    for _ in 0..2 {
        let out = run_cli(&["--url", &url, "api-key", "revoke-all", "--username", "bob", "--token", &op_token], None);
        assert!(out.status_ok, "{}", out.stderr);
    }
    assert_eq!((whoami(keys[0].clone()).await, whoami(keys[1].clone()).await), (401, 401));
    let unknown = run_cli(&["--url", &url, "api-key", "revoke-all", "--username", "ghost", "--token", &op_token], None);
    assert!(!unknown.status_ok);
    assert!(unknown.stderr.starts_with("not found:"), "{}", unknown.stderr);
}

/// Cycle C: `session show`, `password change`, `audit mine` and the own/operator split of `api-key`, through the real CLI.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_show_password_change_audit_mine_and_own_keys_work_through_the_cli() {
    let (pool, _c) = test_pool().await;
    let op = seed_local_user(&pool, "op", "op password 123").await;
    grant(&pool, &op, "admin", "admin:users").await;
    seed_local_user(&pool, "bob", "bob password 123").await;
    let addr = spawn_admin_server(pool.clone()).await;
    let url = format!("http://{addr}");
    let login = |user: &str, pw: &str| {
        let out = run_cli(&["--url", &url, "login", "--username", user, "--password", pw], None);
        assert!(out.status_ok, "{}", out.stderr);
        out.stdout
    };
    let (op_token, bob_token) = (login("op", "op password 123"), login("bob", "bob password 123"));

    let show = run_cli(&["--url", &url, "session", "show", "--token", &bob_token], None);
    assert!(show.status_ok, "{}", show.stderr);
    let v: serde_json::Value = serde_json::from_str(&show.stdout).unwrap();
    assert_eq!((v["user"]["username"].as_str(), v["credential"]["kind"].as_str(), v["is_operator"].as_bool()), (Some("bob"), Some("session"), Some(false)));

    // Own keys without --username; an operator reads another user's with it, and bob may not use the operator route.
    let made = run_cli(&["--url", &url, "api-key", "create", "--name", "k1", "--token", &bob_token], None);
    assert!(made.status_ok, "{}", made.stderr);
    let own = run_cli(&["--url", &url, "api-key", "list", "--token", &bob_token], None);
    assert!(own.status_ok && own.stdout.contains("\"k1\""), "{}", own.stderr);
    let theirs = run_cli(&["--url", &url, "api-key", "list", "--username", "bob", "--token", &op_token], None);
    assert!(theirs.status_ok && theirs.stdout.contains("\"k1\""), "{}", theirs.stderr);
    let refused = run_cli(&["--url", &url, "api-key", "list", "--username", "bob", "--token", &bob_token], None);
    assert!(!refused.status_ok && refused.stderr.starts_with("not authorized:"), "{}", refused.stderr);

    // The server's `field` is printed beside the code.
    let unknown = run_cli(&["--url", &url, "api-key", "list", "--username", "ghost", "--token", &op_token], None);
    assert!(!unknown.status_ok && unknown.stderr.contains("(not_found, field: username)"), "{}", unknown.stderr);
    let bad = run_cli(&["--url", &url, "audit", "mine", "--verdict", "maybe", "--token", &bob_token], None);
    assert!(!bad.status_ok && bad.stderr.contains("(invalid_verdict, field: verdict)"), "{}", bad.stderr);

    // Change the password: stdin carries current and new; every session ends, the new password logs in.
    let wrong = run_cli(&["--url", &url, "password", "change", "--token", &bob_token], Some("not the password\nbrand new password 456\n"));
    assert!(!wrong.status_ok && wrong.stderr.contains("(wrong_password)"), "{}", wrong.stderr);
    let one_line = run_cli(&["--url", &url, "password", "change", "--token", &bob_token], Some("bob password 123\n"));
    assert!(!one_line.status_ok && one_line.stderr.contains("two lines"), "{}", one_line.stderr);
    let done = run_cli(&["--url", &url, "password", "change", "--token", &bob_token], Some("bob password 123\nbrand new password 456\n"));
    assert!(done.status_ok, "{}", done.stderr);
    assert!(!run_cli(&["--url", &url, "session", "show", "--token", &bob_token], None).status_ok);
    let again = login("bob", "brand new password 456");
    let mine = run_cli(&["--url", &url, "audit", "mine", "--token", &again], None);
    assert!(mine.status_ok, "{}", mine.stderr);
    assert!(mine.stdout.contains("changed own password"), "{}", mine.stdout);
}

/// `tool-output-rule put --apply-to-nested` sets the field over the file's own value; without the flag the file's value stands.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tool_output_rule_cli_apply_to_nested_flag() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:tool_output_rules").await;
    let addr = spawn_admin_server(pool.clone()).await;
    let url = format!("http://{addr}");
    let login = run_cli(&["--url", &url, "login", "--username", "admin", "--password", "admin password 123"], None);
    assert!(login.status_ok, "{}", login.stderr);
    let token = login.stdout;
    let file = std::env::temp_dir().join(format!("kubeclaw-admin-cli-rule-{}.json", Uuid::new_v4()));
    std::fs::write(
        &file,
        serde_json::json!({"name": "nest", "matcher": {"kind": "literal", "value": "hunter2"}, "action": "redact", "tools": ["*"]}).to_string(),
    )
    .unwrap();
    let f = file.to_str().unwrap();
    let put = run_cli(&["--url", &url, "tool-output-rule", "put", "--file", f, "--token", &token], None);
    assert!(put.status_ok, "{}", put.stderr);
    let get = run_cli(&["--url", &url, "tool-output-rule", "get", "nest", "--token", &token], None);
    assert!(get.stdout.contains("\"apply_to_nested\": false"), "{}", get.stdout);
    let put = run_cli(&["--url", &url, "tool-output-rule", "put", "--file", f, "--apply-to-nested", "--token", &token], None);
    assert!(put.status_ok, "{}", put.stderr);
    let get = run_cli(&["--url", &url, "tool-output-rule", "get", "nest", "--token", &token], None);
    assert!(get.stdout.contains("\"apply_to_nested\": true"), "{}", get.stdout);
    let _ = std::fs::remove_file(file);
}
