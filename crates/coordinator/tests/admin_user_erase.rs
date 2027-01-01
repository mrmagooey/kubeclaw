//! `POST /admin/users/:username/erase` (S1.6, #52).

use kubeclaw_broker::{Catalog, KeyRing};
use kubeclaw_coordinator::secrets::writer::FakeSecretWriter;
use kubeclaw_coordinator::secrets::SecretsConfig;
use kubeclaw_coordinator::turn::control::{
    Admission, Canceller, Denied, Entered, Owner, SlotKey, TurnControl,
};
use kubeclaw_coordinator::{admin_router, AdminState, ConnectionRegistry, LocalAuthenticator};
use kubeclaw_policy::SqlPolicyEngine;
use kubeclaw_store::conversation::{claim_or_load, Claimed};
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

async fn spawn_admin(
    pool: PgPool,
    turns: Arc<TurnControl>,
    busy: Duration,
) -> std::net::SocketAddr {
    spawn_admin_with(pool, turns, busy, Arc::new(FakeSecretWriter::new())).await
}

async fn spawn_admin_with(
    pool: PgPool,
    turns: Arc<TurnControl>,
    busy: Duration,
    writer: Arc<FakeSecretWriter>,
) -> std::net::SocketAddr {
    let state = Arc::new(
        AdminState::new(
            Arc::new(LocalAuthenticator::new(pool.clone())),
            Arc::new(SqlPolicyEngine::new(pool.clone())),
            pool,
            Arc::new(Catalog { entries: vec![] }),
            Arc::new(ConnectionRegistry::new()),
            KeyRing::generate("k1"),
            turns,
            kubeclaw_coordinator::admin::ChannelVerifiers::all_for_tests(),
            kubeclaw_coordinator::admin::AgentLimits::default_for_tests(),
        )
        .with_conversation_busy_wait(busy)
        .with_secrets(writer, Arc::new(SecretsConfig::default())),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, admin_router(state)).await.unwrap() });
    addr
}

async fn insert_channel(pool: &PgPool, id: &str) {
    let ty = format!("{id}-type");
    sqlx::query("INSERT INTO channel_manifest (type, image, credential_mode, verification, features) VALUES ($1, $2, 'brokered', 'none', '{}'::jsonb)")
        .bind(&ty).bind(format!("registry.example/chan@sha256:{}", "0".repeat(64))).execute(pool).await.unwrap();
    sqlx::query("INSERT INTO channel_instance (id, type, config, credential_ref) VALUES ($1, $2, '{}'::jsonb, NULL)")
        .bind(id).bind(&ty).execute(pool).await.unwrap();
}

/// A conversation in instance `c1`; `owner` Some = created by that principal with claim, None = a shared (legacy) one.
async fn conv(pool: &PgPool, r: &str, owner: Option<PrincipalId>) -> Uuid {
    let (p, claim) = match owner {
        Some(o) => (o.0, true),
        None => (kubeclaw_store::ANONYMOUS_PRINCIPAL, false),
    };
    let Claimed::Owned(row) = claim_or_load(pool, "c1", r, p, claim).await.unwrap() else {
        panic!("owned")
    };
    row.id.0
}

async fn root_token(pool: &PgPool, addr: std::net::SocketAddr, client: &reqwest::Client) -> String {
    let root = seed_local_user(pool, "conv-root", "correct-horse-battery-300").await;
    grant(pool, &root, "admin", "admin:*").await;
    login(client, addr, "conv-root", "correct-horse-battery-300").await
}

async fn test_pool() -> (PgPool, kubeclaw_test_support::Guard) {
    kubeclaw_test_support::fresh_db().await
}

async fn seed_local_user(pool: &PgPool, username: &str, password: &str) -> PrincipalId {
    use argon2::password_hash::rand_core::OsRng;
    use argon2::password_hash::{PasswordHasher, SaltString};
    use argon2::Argon2;
    let salt = SaltString::generate(&mut OsRng);
    let hash = Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .unwrap()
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

async fn grant(pool: &PgPool, principal: &PrincipalId, verb: &str, resource: &str) {
    let role_id = Uuid::new_v4();
    sqlx::query("INSERT INTO role (id, name) VALUES ($1, $2)")
        .bind(role_id)
        .bind(format!("test-role-{role_id}"))
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, $2, $3)")
        .bind(role_id)
        .bind(verb)
        .bind(resource)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, 'user', $2)",
    )
    .bind(role_id)
    .bind(principal.0.to_string())
    .execute(pool)
    .await
    .unwrap();
}

async fn login(
    client: &reqwest::Client,
    addr: std::net::SocketAddr,
    username: &str,
    password: &str,
) -> String {
    client
        .post(format!("http://{addr}/v1/session"))
        .json(&json!({ "type": "local", "username": username, "password": password }))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap()["token"]
        .as_str()
        .unwrap()
        .to_string()
}

/// Percent-encodes a path segment (an OIDC-provisioned username embeds the issuer URL).
fn pct(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b':' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

async fn erase(
    client: &reqwest::Client,
    addr: std::net::SocketAddr,
    token: &str,
    who: &str,
) -> reqwest::Response {
    client
        .post(format!("http://{addr}/admin/users/{}/erase", pct(who)))
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
}
async fn set_status(pool: &PgPool, who: &str, status: &str) {
    sqlx::query(r#"UPDATE "user" SET status = $2, status_changed_at = now() WHERE username = $1"#)
        .bind(who)
        .bind(status)
        .execute(pool)
        .await
        .unwrap();
}
async fn n(pool: &PgPool, sql: &str, id: Uuid) -> i64 {
    sqlx::query_scalar(sql)
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn job(pool: &PgPool, p: PrincipalId, r: &str) -> Uuid {
    use kubeclaw_store::task::{create_task, job_external_id, CreateOutcome, NewTask};
    let conv = kubeclaw_store::conversation::load_or_create_conversation(pool, "c1", r)
        .await
        .unwrap();
    let id = Uuid::new_v4();
    let ext = job_external_id(id);
    let out = create_task(
        pool,
        &NewTask {
            scope_from: None,
            budget: None,
            max_running_per_principal: kubeclaw_store::task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
            chain_depth: 0,
            source: "job",
            id: Some(id),
            global_cap: Some(1000),
            capability: "slow",
            external_id: &ext,
            principal: p,
            channel_instance: "c1",
            conversation_ref: r,
            conversation_id: conv.0,
            origin_turn_id: "turn-0",
            description: "background tool slow",
            deadline_seconds: 3600,
            refuse: None,
            origin_tool: None,
            parent: None,
        },
    )
    .await
    .unwrap();
    match out {
        CreateOutcome::Created(row) => row.id.0,
        other => panic!("{other:?}"),
    }
}
#[tokio::test]
async fn erase_requires_the_target_to_be_disabled_first() {
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "c1").await;
    let victim = seed_local_user(&pool, "victim", "correct-horse-battery-310").await;
    let cid = conv(&pool, "r1", Some(victim)).await;
    let addr = spawn_admin(
        pool.clone(),
        Arc::new(TurnControl::default()),
        Duration::from_secs(10),
    )
    .await;
    let client = reqwest::Client::new();
    let token = root_token(&pool, addr, &client).await;
    let r = erase(&client, addr, &token, "victim").await;
    assert_eq!(r.status(), reqwest::StatusCode::CONFLICT);
    assert_eq!(
        r.json::<Value>().await.unwrap()["code"],
        "user_not_disabled"
    );
    assert_eq!(
        n(
            &pool,
            "SELECT count(*) FROM conversation WHERE id = $1",
            cid
        )
        .await,
        1,
        "nothing erased"
    );
}

#[tokio::test]
async fn erase_refuses_self_anonymous_service_unknown_and_a_dominating_target() {
    let (pool, _c) = test_pool().await;
    let narrow = seed_local_user(&pool, "narrow", "correct-horse-battery-311").await;
    grant(&pool, &narrow, "admin", "admin:users").await;
    let strong = seed_local_user(&pool, "strong", "correct-horse-battery-312").await;
    grant(&pool, &strong, "admin", "admin:*").await;
    sqlx::query(
        r#"INSERT INTO "user" (username, status, kind) VALUES ('svc:bot', 'disabled', 'service')"#,
    )
    .execute(&pool)
    .await
    .unwrap();
    set_status(&pool, "strong", "disabled").await;
    let addr = spawn_admin(
        pool.clone(),
        Arc::new(TurnControl::default()),
        Duration::from_secs(10),
    )
    .await;
    let client = reqwest::Client::new();
    let nt = login(&client, addr, "narrow", "correct-horse-battery-311").await;
    let me = erase(&client, addr, &nt, "narrow").await;
    assert_eq!(me.status(), reqwest::StatusCode::CONFLICT, "self");
    let me: Value = me.json().await.unwrap();
    assert_eq!(me["code"], "cannot_erase_self");
    assert_eq!(me["message"], "cannot erase your own account");
    assert_eq!(
        erase(&client, addr, &nt, "anonymous").await.status(),
        reqwest::StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        erase(&client, addr, &nt, "svc:bot").await.status(),
        reqwest::StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        erase(&client, addr, &nt, "ghost").await.status(),
        reqwest::StatusCode::NOT_FOUND
    );
    let dom = erase(&client, addr, &nt, "strong").await;
    assert_eq!(dom.status(), reqwest::StatusCode::FORBIDDEN);
    assert_eq!(
        dom.json::<Value>().await.unwrap()["code"],
        "escalation_refused"
    );
}

#[tokio::test]
async fn erase_removes_the_erased_list_and_keeps_the_tombstone() {
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "c1").await;
    let victim = seed_local_user(&pool, "victim", "correct-horse-battery-313").await;
    sqlx::query(r#"UPDATE "user" SET email = 'v@example.test' WHERE id = $1"#)
        .bind(victim.0)
        .execute(&pool)
        .await
        .unwrap();
    let owned = conv(&pool, "r-owned", Some(victim)).await;
    let shared = conv(&pool, "r-room", None).await;
    sqlx::query(
        "INSERT INTO identity (provider, subject, user_id) VALUES ('channel:c1', 'U9', $1)",
    )
    .bind(victim.0)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO message (conversation_id, role, content, native_identity) VALUES ($1, 'user', '\"room chatter\"'::jsonb, 'U9')").bind(shared).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO message (conversation_id, role, content) VALUES ($1, 'user', '\"private\"'::jsonb)").bind(owned).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO admin_api_key (user_id, name, key_hash, prefix) VALUES ($1, 'k', 'hash-1', 'abcdefgh')").bind(victim.0).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO schedule (principal, channel_instance_id, conversation_ref, payload, trigger_kind, cron_expr, next_fire_at) VALUES ($1, 'c1', 'r-owned', 'p', 'cron', '* * * * *', now() + interval '1 day')")
        .bind(victim.0).execute(&pool).await.unwrap();
    // a per-user service with a secret_meta row (the backend of AdminState::new in tests is the in-memory writer)
    sqlx::query("INSERT INTO service (name, owner_user_id, scope, host, port, position, status, created_by) VALUES ('svc1', $1, 'per_user', 'api.example.test', 443, '{\"type\":\"bearer\"}'::jsonb, 'active', 'test')")
        .bind(victim.0).execute(&pool).await.unwrap();
    let sid: Uuid = sqlx::query_scalar("SELECT id FROM service WHERE owner_user_id = $1")
        .bind(victim.0)
        .fetch_one(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO secret_meta (owner_user_id, key, mode, version, updated_by) VALUES ($1, $2, 'managed', 1, 'test')")
        .bind(victim.0).bind(sid.to_string()).execute(&pool).await.unwrap();
    set_status(&pool, "victim", "disabled").await;
    let addr = spawn_admin(
        pool.clone(),
        Arc::new(TurnControl::default()),
        Duration::from_secs(10),
    )
    .await;
    let client = reqwest::Client::new();
    let token = root_token(&pool, addr, &client).await;

    let r = erase(&client, addr, &token, "victim").await;
    assert_eq!(r.status(), reqwest::StatusCode::OK);
    let body = r.json::<Value>().await.unwrap();
    assert_eq!(body["conversations_erased"], 1);
    assert_eq!(body["schedules_removed"], 1);
    assert_eq!(body["services_removed"], 1);
    assert_eq!(body["volumes_pending"], 0, "the managed-volume count is always reported");
    assert_eq!(body["conversation_members_removed"], 0, "the roster-row count is always reported");
    assert_eq!(body["native_identity_scrubbed"], 1);
    assert_eq!(
        n(
            &pool,
            "SELECT count(*) FROM conversation WHERE id = $1",
            owned
        )
        .await,
        0,
        "owned conversation gone"
    );
    assert_eq!(
        n(
            &pool,
            "SELECT count(*) FROM message WHERE conversation_id = $1",
            shared
        )
        .await,
        1,
        "room content stays"
    );
    let label: Option<String> =
        sqlx::query_scalar("SELECT native_identity FROM message WHERE conversation_id = $1")
            .bind(shared)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        label.as_deref(),
        Some(kubeclaw_store::ERASED_NATIVE_IDENTITY),
        "only the label is scrubbed, to the fixed erased marker"
    );
    assert_eq!(
        n(
            &pool,
            "SELECT count(*) FROM admin_api_key WHERE user_id = $1",
            victim.0
        )
        .await,
        0
    );
    assert_eq!(
        n(
            &pool,
            "SELECT count(*) FROM schedule WHERE principal = $1",
            victim.0
        )
        .await,
        0
    );
    assert_eq!(
        n(
            &pool,
            "SELECT count(*) FROM service WHERE owner_user_id = $1",
            victim.0
        )
        .await,
        0
    );
    assert_eq!(
        n(
            &pool,
            "SELECT count(*) FROM secret_meta WHERE owner_user_id = $1",
            victim.0
        )
        .await,
        0
    );
    assert_eq!(
        n(
            &pool,
            "SELECT count(*) FROM identity WHERE user_id = $1",
            victim.0
        )
        .await,
        1,
        "identity rows are what keep the block"
    );
    let (status, email, pw): (String, Option<String>, Option<String>) =
        sqlx::query_as(r#"SELECT status, email, password_hash FROM "user" WHERE id = $1"#)
            .bind(victim.0)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!((status.as_str(), email, pw), ("disabled", None, None));
    // audit rows hold the UUID, never the username or email
    let leaked: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE reason LIKE '%victim%' OR reason LIKE '%example.test%'").fetch_one(&pool).await.unwrap();
    assert_eq!(leaked, 0);
    // idempotent re-run
    let again = erase(&client, addr, &token, "victim").await;
    assert_eq!(again.status(), reqwest::StatusCode::OK);
    let b2 = again.json::<Value>().await.unwrap();
    assert_eq!(
        (
            b2["conversations_erased"].as_u64(),
            b2["schedules_removed"].as_u64(),
            b2["services_removed"].as_u64()
        ),
        (Some(0), Some(0), Some(0))
    );
}

#[tokio::test]
async fn erase_cancels_the_targets_running_and_queued_turns() {
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "c1").await;
    let victim = seed_local_user(&pool, "victim", "correct-horse-battery-314").await;
    conv(&pool, "r1", Some(victim)).await;
    set_status(&pool, "victim", "disabled").await;
    let turns = Arc::new(TurnControl::default());
    let adm = |id: &str| Admission {
        turn_id: id.into(),
        owner: Owner::new(victim, ""),
        idempotency_key: None,
    };
    let Entered::Running(guard) = turns.enter(SlotKey::new("c1", "r1"), adm("t-run")) else {
        panic!("running")
    };
    let Entered::Queued(waiter) = turns.enter(SlotKey::new("c1", "r1"), adm("t-queued")) else {
        panic!("queued")
    };
    let tok = turns.running_token("t-run").unwrap();
    tokio::spawn(async move {
        tok.cancelled().await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        drop(guard);
    });
    let addr = spawn_admin(pool.clone(), turns, Duration::from_secs(10)).await;
    let client = reqwest::Client::new();
    let token = root_token(&pool, addr, &client).await;
    assert_eq!(
        erase(&client, addr, &token, "victim").await.status(),
        reqwest::StatusCode::OK
    );
    assert!(
        matches!(
            waiter.wait().await,
            Err(Denied::Cancelled(Canceller::Admin(_)))
        ),
        "the queued turn was cancelled, not granted the slot"
    );
}

#[tokio::test]
async fn erased_user_cannot_be_reprovisioned() {
    let (pool, _c) = test_pool().await;
    let identity = kubeclaw_store::identity::VerifiedOidcIdentity {
        issuer: "https://issuer.example.test".into(),
        subject: "sub-1".into(),
        email: None,
        groups: vec![],
        email_verified: false,
    };
    let p = kubeclaw_store::identity::resolve_or_provision_oidc(&pool, &identity)
        .await
        .unwrap()
        .principal()
        .unwrap();
    let name: String = sqlx::query_scalar(r#"SELECT username FROM "user" WHERE id = $1"#)
        .bind(p.0)
        .fetch_one(&pool)
        .await
        .unwrap();
    set_status(&pool, &name, "disabled").await;
    let addr = spawn_admin(
        pool.clone(),
        Arc::new(TurnControl::default()),
        Duration::from_secs(10),
    )
    .await;
    let client = reqwest::Client::new();
    let token = root_token(&pool, addr, &client).await;
    assert_eq!(
        erase(&client, addr, &token, &name).await.status(),
        reqwest::StatusCode::OK
    );
    let users_before: i64 = sqlx::query_scalar(r#"SELECT count(*) FROM "user""#)
        .fetch_one(&pool)
        .await
        .unwrap();
    let again = kubeclaw_store::identity::resolve_or_provision_oidc(&pool, &identity)
        .await
        .unwrap()
        .principal()
        .unwrap();
    assert_eq!(
        again, p,
        "the same (disabled) tombstone, not a fresh principal"
    );
    let users_after: i64 = sqlx::query_scalar(r#"SELECT count(*) FROM "user""#)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(users_before, users_after, "no user row was provisioned");
    let status: String = sqlx::query_scalar(r#"SELECT status FROM "user" WHERE id = $1"#)
        .bind(p.0)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(status, "disabled");
}

#[tokio::test]
async fn erase_deletes_the_backend_secret_values_not_just_the_rows() {
    let (pool, _c) = test_pool().await;
    let victim = seed_local_user(&pool, "victim", "correct-horse-battery-315").await;
    let other = seed_local_user(&pool, "other", "correct-horse-battery-316").await;
    sqlx::query("INSERT INTO service (name, owner_user_id, scope, host, port, position, status, created_by) VALUES ('svc1', $1, 'per_user', 'api.example.test', 443, '{\"type\":\"bearer\"}'::jsonb, 'active', 'test')")
        .bind(victim.0).execute(&pool).await.unwrap();
    let sid: Uuid = sqlx::query_scalar("SELECT id FROM service WHERE owner_user_id = $1")
        .bind(victim.0)
        .fetch_one(&pool)
        .await
        .unwrap();
    let svc_key = sid.to_string();
    // a stray per-user key (e.g. the victim's value on a shared template) and an unrelated user's key
    for (o, k) in [
        (victim.0, svc_key.as_str()),
        (victim.0, "stray-key"),
        (other.0, "other-key"),
    ] {
        sqlx::query("INSERT INTO secret_meta (owner_user_id, key, mode, version, updated_by) VALUES ($1, $2, 'managed', 1, 'test')")
            .bind(o).bind(k).execute(&pool).await.unwrap();
    }
    let writer = Arc::new(FakeSecretWriter::new());
    writer.seed(Some(victim.0), &svc_key, "s3cret-1", None);
    writer.seed(Some(victim.0), "stray-key", "s3cret-2", None);
    writer.seed(Some(other.0), "other-key", "keep-me", None);
    set_status(&pool, "victim", "disabled").await;
    let addr = spawn_admin_with(
        pool.clone(),
        Arc::new(TurnControl::default()),
        Duration::from_secs(10),
        writer.clone(),
    )
    .await;
    let client = reqwest::Client::new();
    let token = root_token(&pool, addr, &client).await;
    let r = erase(&client, addr, &token, "victim").await;
    assert_eq!(r.status(), reqwest::StatusCode::OK);
    let body = r.json::<Value>().await.unwrap();
    assert_eq!(
        (
            body["services_removed"].as_u64(),
            body["secrets_removed"].as_u64()
        ),
        (Some(1), Some(1))
    );
    assert!(
        !writer.contains(Some(victim.0), &svc_key),
        "the service key's backend value is gone"
    );
    assert!(
        !writer.contains(Some(victim.0), "stray-key"),
        "the stray key's backend value is gone"
    );
    assert!(
        writer.contains(Some(other.0), "other-key"),
        "another user's value is untouched"
    );
    assert_eq!(
        n(
            &pool,
            "SELECT count(*) FROM secret_meta WHERE owner_user_id = $1",
            victim.0
        )
        .await,
        0
    );
    assert_eq!(
        n(
            &pool,
            "SELECT count(*) FROM secret_meta WHERE owner_user_id = $1",
            other.0
        )
        .await,
        1
    );
}

#[tokio::test]
async fn a_backend_failure_leaves_the_erase_resumable_and_the_tombstone_unfinished() {
    let (pool, _c) = test_pool().await;
    let victim = seed_local_user(&pool, "victim", "correct-horse-battery-317").await;
    sqlx::query("INSERT INTO secret_meta (owner_user_id, key, mode, version, updated_by) VALUES ($1, 'stray-key', 'managed', 1, 'test')")
        .bind(victim.0).execute(&pool).await.unwrap();
    let writer = Arc::new(FakeSecretWriter::new());
    writer.seed(Some(victim.0), "stray-key", "v", None);
    writer.set_failure(Some(
        kubeclaw_coordinator::secrets::writer::SecretWriteError::Unavailable("down".into()),
    ));
    set_status(&pool, "victim", "disabled").await;
    let addr = spawn_admin_with(
        pool.clone(),
        Arc::new(TurnControl::default()),
        Duration::from_secs(10),
        writer.clone(),
    )
    .await;
    let client = reqwest::Client::new();
    let token = root_token(&pool, addr, &client).await;
    assert_eq!(
        erase(&client, addr, &token, "victim").await.status(),
        reqwest::StatusCode::INTERNAL_SERVER_ERROR
    );
    assert!(writer.contains(Some(victim.0), "stray-key"));
    assert_eq!(
        n(
            &pool,
            "SELECT count(*) FROM secret_meta WHERE owner_user_id = $1",
            victim.0
        )
        .await,
        1,
        "meta kept so a re-run finds the key"
    );
    writer.set_failure(None);
    assert_eq!(
        erase(&client, addr, &token, "victim").await.status(),
        reqwest::StatusCode::OK
    );
    assert!(!writer.contains(Some(victim.0), "stray-key"));
}

#[tokio::test]
async fn erase_cancels_the_targets_running_background_job_so_the_reaper_deletes_it() {
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "c1").await;
    let victim = seed_local_user(&pool, "victim", "correct-horse-battery-318").await;
    let running = job(&pool, victim, "r-job").await;
    // a capability that declares the completion hook: a cancel by anything but the erase would give it an event row
    sqlx::query("INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks) VALUES ('notifier', $1, 'http://notifier.invalid/mcp', '{}'::text[], ARRAY['kubeclaw.on_task_complete'])")
        .bind(format!("registry.example/notifier@sha256:{}", "0".repeat(64)))
        .execute(&pool).await.unwrap();
    set_status(&pool, "victim", "disabled").await;
    let addr = spawn_admin(
        pool.clone(),
        Arc::new(TurnControl::default()),
        Duration::from_secs(10),
    )
    .await;
    let client = reqwest::Client::new();
    let token = root_token(&pool, addr, &client).await;
    assert_eq!(
        erase(&client, addr, &token, "victim").await.status(),
        reqwest::StatusCode::OK
    );
    let (status, by): (String, Option<String>) =
        sqlx::query_as("SELECT status, cancelled_by FROM task WHERE id = $1")
            .bind(running)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(status, "cancelled");
    let events: i64 = sqlx::query_scalar("SELECT count(*) FROM task_event_outbox WHERE task_id = $1")
        .bind(running)
        .fetch_one(&pool)
        .await
        .unwrap();
    // smoke check only: the erase deletes the user's undelivered rows either way, so this holds even if a sending cancel ran;
    // the scans in task_cancel_paths_scan.rs and cap_notice_writers.rs are what pin the erase call.
    assert_eq!(events, 0, "the erase cancels without an event");
    assert!(
        by.as_deref().unwrap().starts_with("admin:"),
        "cancelled through the admin task-cancel path, got {by:?}"
    );
    // the reaper's input: terminal job row whose Kubernetes Job has not been deleted yet
    let reapable = kubeclaw_store::task::unreaped_job_rows(&pool, 10)
        .await
        .unwrap();
    assert!(
        reapable.iter().any(|r| r.id.0 == running),
        "the Job is left for the reaper to delete"
    );
}

#[tokio::test]
async fn every_accepted_erase_writes_exactly_one_audit_row_even_when_nothing_was_erasable() {
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "c1").await;
    let empty = seed_local_user(&pool, "empty", "correct-horse-battery-319").await;
    let busy = seed_local_user(&pool, "busy", "correct-horse-battery-320").await;
    sqlx::query("INSERT INTO schedule (principal, channel_instance_id, conversation_ref, payload, trigger_kind, cron_expr, next_fire_at) VALUES ($1, 'c1', 'r', 'p', 'cron', '* * * * *', now() + interval '1 day')")
        .bind(busy.0).execute(&pool).await.unwrap();
    set_status(&pool, "empty", "disabled").await;
    set_status(&pool, "busy", "disabled").await;
    let addr = spawn_admin(
        pool.clone(),
        Arc::new(TurnControl::default()),
        Duration::from_secs(10),
    )
    .await;
    let client = reqwest::Client::new();
    let token = root_token(&pool, addr, &client).await;
    let rows = |who: Uuid| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM authz_audit WHERE resource = $1 AND verb = 'admin'",
            )
            .bind(format!("user:{who}"))
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    assert_eq!(
        erase(&client, addr, &token, "empty").await.status(),
        reqwest::StatusCode::OK
    );
    assert_eq!(
        rows(empty.0).await,
        1,
        "an erase with nothing to erase is still audited"
    );
    assert_eq!(
        erase(&client, addr, &token, "busy").await.status(),
        reqwest::StatusCode::OK
    );
    assert_eq!(
        rows(busy.0).await,
        1,
        "one row, not the store's plus the route's"
    );
}

#[tokio::test]
async fn a_busy_owned_conversation_is_409_and_a_rerun_completes_with_one_more_audit_row() {
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "c1").await;
    let victim = seed_local_user(&pool, "victim", "correct-horse-battery-321").await;
    let owned = conv(&pool, "r-busy", Some(victim)).await;
    sqlx::query("INSERT INTO schedule (principal, channel_instance_id, conversation_ref, payload, trigger_kind, cron_expr, next_fire_at) VALUES ($1, 'c1', 'r-busy', 'p', 'cron', '* * * * *', now() + interval '1 day')")
        .bind(victim.0).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO secret_meta (owner_user_id, key, mode, version, updated_by) VALUES ($1, 'stray', 'managed', 1, 'test')")
        .bind(victim.0).execute(&pool).await.unwrap();
    set_status(&pool, "victim", "disabled").await;
    let turns = Arc::new(TurnControl::default());
    // a turn of ANOTHER principal holds the slot and never yields it
    let Entered::Running(held) = turns.enter(
        SlotKey::new("c1", "r-busy"),
        Admission {
            turn_id: "t-stuck".into(),
            owner: Owner::new(PrincipalId(Uuid::new_v4()), ""),
            idempotency_key: None,
        },
    ) else {
        panic!("running")
    };
    let writer = Arc::new(FakeSecretWriter::new());
    writer.seed(Some(victim.0), "stray", "v", None);
    let addr = spawn_admin_with(
        pool.clone(),
        turns,
        Duration::from_millis(250),
        writer.clone(),
    )
    .await;
    let client = reqwest::Client::new();
    let token = root_token(&pool, addr, &client).await;
    let audit = |who: Uuid| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM authz_audit WHERE resource = $1 AND verb = 'admin'",
            )
            .bind(format!("user:{who}"))
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };

    let r = erase(&client, addr, &token, "victim").await;
    assert_eq!(r.status(), reqwest::StatusCode::CONFLICT);
    assert_eq!(
        r.json::<Value>().await.unwrap()["code"],
        "conversation_busy"
    );
    assert_eq!(
        n(
            &pool,
            "SELECT count(*) FROM conversation WHERE id = $1",
            owned
        )
        .await,
        1,
        "the busy conversation is untouched"
    );
    assert_eq!(
        n(
            &pool,
            "SELECT count(*) FROM schedule WHERE principal = $1",
            victim.0
        )
        .await,
        1,
        "later steps have not run"
    );
    assert_eq!(audit(victim.0).await, 0);

    drop(held);
    let r = erase(&client, addr, &token, "victim").await;
    assert_eq!(r.status(), reqwest::StatusCode::OK);
    assert_eq!(r.json::<Value>().await.unwrap()["conversations_erased"], 1);
    assert_eq!(
        n(
            &pool,
            "SELECT count(*) FROM conversation WHERE id = $1",
            owned
        )
        .await,
        0
    );
    assert!(!writer.contains(Some(victim.0), "stray"));
    assert_eq!(
        audit(victim.0).await,
        1,
        "exactly one row for the completed erase"
    );
}

#[tokio::test]
async fn enabling_an_erased_user_is_409_user_erased() {
    let (pool, _c) = test_pool().await;
    let victim = seed_local_user(&pool, "victim", "correct-horse-battery-320").await;
    let addr = spawn_admin(
        pool.clone(),
        Arc::new(TurnControl::default()),
        Duration::from_secs(10),
    )
    .await;
    let client = reqwest::Client::new();
    let token = root_token(&pool, addr, &client).await;
    set_status(&pool, "victim", "disabled").await;
    let enable = |who: &'static str| {
        let client = client.clone();
        let token = token.clone();
        async move {
            client
                .post(format!("http://{addr}/admin/users/{}/enable", pct(who)))
                .bearer_auth(token)
                .send()
                .await
                .unwrap()
        }
    };
    // control: before the erase, enable works (and puts the user back to disabled for the erase)
    let ok = enable("victim").await;
    assert_eq!(ok.status(), reqwest::StatusCode::OK);
    set_status(&pool, "victim", "disabled").await;
    assert_eq!(
        erase(&client, addr, &token, "victim").await.status(),
        reqwest::StatusCode::OK
    );
    let refused = enable("victim").await;
    assert_eq!(refused.status(), reqwest::StatusCode::CONFLICT);
    let body = refused.json::<Value>().await.unwrap();
    assert_eq!(body["code"], "user_erased", "{body}");
    assert_eq!(
        sqlx::query_scalar::<_, String>(r#"SELECT status FROM "user" WHERE id = $1"#)
            .bind(victim.0)
            .fetch_one(&pool)
            .await
            .unwrap(),
        "disabled"
    );
}

// ---------- warm sandbox pods are deleted after an erase (W8) ----------

async fn spawn_admin_with_jobs(
    pool: PgPool,
    jobs: Arc<kubeclaw_coordinator::jobs::FakeJobRunner>,
) -> std::net::SocketAddr {
    let state = Arc::new(
        AdminState::new(
            Arc::new(LocalAuthenticator::new(pool.clone())),
            Arc::new(SqlPolicyEngine::new(pool.clone())),
            pool,
            Arc::new(Catalog { entries: vec![] }),
            Arc::new(ConnectionRegistry::new()),
            KeyRing::generate("k1"),
            Arc::new(TurnControl::default()),
            kubeclaw_coordinator::admin::ChannelVerifiers::all_for_tests(),
            kubeclaw_coordinator::admin::AgentLimits::default_for_tests(),
        )
        .with_jobs(jobs),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, admin_router(state)).await.unwrap() });
    addr
}

/// A live warm row of `principal` in `conv` and its pod in the fake; returns the pod name.
async fn warm_row(pool: &PgPool, jobs: &kubeclaw_coordinator::jobs::FakeJobRunner, principal: Uuid, conv: Uuid) -> String {
    use kubeclaw_coordinator::jobs::{WarmPhase, WarmPodSpec, WorkSource};
    use kubeclaw_store::warm_sandbox::{start_row, Caps, NewWarm};
    let id = Uuid::new_v4();
    let pod = format!("kc-warm-{}", &id.simple().to_string()[..12]);
    start_row(
        pool,
        &NewWarm { id, sandbox: "box", principal, conversation_id: conv, task_id: None, pod_name: &pod, fingerprint: "fp", lifetime: Duration::from_secs(3600) },
        Caps { per_principal: 5, task_per_principal: 5, total: 50 },
        Uuid::new_v4(),
        Duration::from_secs(60),
    )
    .await
    .unwrap();
    let entry = kubeclaw_coordinator::turn::sandbox::SandboxEntry::from_manifest(&kubeclaw_store::sandbox::SandboxManifest {
        name: "box".into(),
        image: "img".into(),
        description: "d".into(),
        commands: json!({"mode": "any"}),
        network: "none".into(),
        credentials: vec![],
        runtime_class: None,
        limits: json!({"timeout_seconds": 60, "cpu": "1", "memory": "512Mi", "output_max_bytes": 1024, "work_mib": 16}),
        approval: "always".into(),
        warm: None,
        run_as: None,
        volumes: vec![],
        export: true,
    })
    .unwrap();
    jobs.insert_warm_pod(
        WarmPodSpec { pod_name: pod.clone(), warm_id: id, tool: entry.job_row("/", 60), lifetime: Duration::from_secs(3600), work: WorkSource::EmptyDir, mounts: Vec::new(), scope: kubeclaw_broker::ScopeClaim::Unscoped, egress_admitted: None },
        WarmPhase::Running,
        chrono::Utc::now(),
    );
    pod
}

#[tokio::test]
async fn the_user_erase_route_deletes_the_users_warm_pods_through_the_wired_runner() {
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "c1").await;
    let victim = seed_local_user(&pool, "warm-victim", "correct-horse-battery-314").await;
    let owned = conv(&pool, "r-owned", Some(victim)).await;
    let shared = conv(&pool, "r-shared", None).await;
    let jobs = Arc::new(kubeclaw_coordinator::jobs::FakeJobRunner::new(Default::default()));
    // One pod in a conversation the user owns, one in a shared room (only the principal erase reaches it).
    let p1 = warm_row(&pool, &jobs, victim.0, owned).await;
    let p2 = warm_row(&pool, &jobs, victim.0, shared).await;
    set_status(&pool, "warm-victim", "disabled").await;
    let addr = spawn_admin_with_jobs(pool.clone(), jobs.clone()).await;
    let client = reqwest::Client::new();
    let token = root_token(&pool, addr, &client).await;
    let r = erase(&client, addr, &token, "warm-victim").await;
    assert_eq!(r.status(), reqwest::StatusCode::OK);
    assert!(jobs.warm_pod_names().is_empty(), "both pods deleted: {p1} {p2}");
}

/// Docs/specs/2026-11-27-v2-thinking.md T5: an assistant row holding signed thinking lives in its conversation, so erasing the owner's
/// conversations removes it.
#[tokio::test]
async fn erase_removes_assistant_rows_that_hold_thinking() {
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "c1").await;
    let victim = seed_local_user(&pool, "victim", "correct-horse-battery-313").await;
    let owned = conv(&pool, "r-owned", Some(victim)).await;
    sqlx::query("INSERT INTO message (conversation_id, role, content) VALUES ($1, 'assistant', $2)")
        .bind(owned)
        .bind(json!([{"type": "thinking", "thinking": "PRIVATE-THOUGHT", "signature": "SIG"}, {"type": "text", "text": "hi"}]))
        .execute(&pool)
        .await
        .unwrap();
    set_status(&pool, "victim", "disabled").await;
    let addr = spawn_admin(pool.clone(), Arc::new(TurnControl::default()), Duration::from_secs(10)).await;
    let client = reqwest::Client::new();
    let token = root_token(&pool, addr, &client).await;
    let r = erase(&client, addr, &token, "victim").await;
    assert_eq!(r.status(), reqwest::StatusCode::OK);
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM message WHERE content::text LIKE '%PRIVATE-THOUGHT%'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(left, 0);
}

/// Data governance errata E1: an ownerless DIRECT conversation only the user wrote in is erased by the admin erase too; a group, and a
/// direct conversation another person also wrote in, stay (with the sender label scrubbed).
#[tokio::test]
async fn erase_removes_the_users_direct_conversations_found_by_sender_and_keeps_groups_and_shared_ones() {
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "c1").await;
    let victim = seed_local_user(&pool, "victim-d", "correct-horse-battery-314").await;
    let other = seed_local_user(&pool, "other-d", "correct-horse-battery-315").await;
    for (who, subject) in [(victim, "V1"), (other, "O1")] {
        sqlx::query("INSERT INTO identity (provider, subject, user_id) VALUES ('channel:c1', $1, $2)")
            .bind(subject)
            .bind(who.0)
            .execute(&pool)
            .await
            .unwrap();
    }
    let mk = |r: &'static str, kind: i32, senders: &'static [&'static str]| {
        let pool = pool.clone();
        async move {
            let c = conv(&pool, r, None).await;
            kubeclaw_store::conversation::record_kind(&pool, kubeclaw_store::conversation::ConversationId(c), kind)
                .await
                .unwrap();
            for s in senders {
                sqlx::query("INSERT INTO message (conversation_id, role, content, native_identity) VALUES ($1, 'user', '\"hi\"'::jsonb, $2)")
                    .bind(c)
                    .bind(*s)
                    .execute(&pool)
                    .await
                    .unwrap();
            }
            c
        }
    };
    let direct = mk("d-victim", 1, &["V1", "V1"]).await;
    let shared_direct = mk("d-both", 1, &["V1", "O1"]).await;
    let group = mk("g-room", 2, &["V1"]).await;
    let others = mk("d-other", 1, &["O1"]).await;

    let client = reqwest::Client::new();
    let addr = spawn_admin(pool.clone(), Arc::new(TurnControl::default()), Duration::from_millis(500)).await;
    let token = root_token(&pool, addr, &client).await;
    set_status(&pool, "victim-d", "disabled").await;
    let r = erase(&client, addr, &token, "victim-d").await;
    assert_eq!(r.status(), 200);
    let body: Value = r.json().await.unwrap();
    assert_eq!(body["conversations_erased"], 1, "{body}");
    let exists = |c: Uuid| {
        let pool = pool.clone();
        async move { n(&pool, "SELECT count(*) FROM conversation WHERE id = $1", c).await }
    };
    assert_eq!(exists(direct).await, 0, "the user's direct conversation is erased");
    for (name, c) in [("shared direct", shared_direct), ("group", group), ("other's direct", others)] {
        assert_eq!(exists(c).await, 1, "{name} stays");
    }
}

#[tokio::test]
async fn a_direct_conversation_that_gains_another_sender_while_waiting_for_its_slot_is_not_erased() {
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "c1").await;
    let victim = seed_local_user(&pool, "victim-t", "correct-horse-battery-316").await;
    let other = seed_local_user(&pool, "other-t", "correct-horse-battery-317").await;
    for (who, subject) in [(victim, "V1"), (other, "O1")] {
        sqlx::query("INSERT INTO identity (provider, subject, user_id) VALUES ('channel:c1', $1, $2)")
            .bind(subject)
            .bind(who.0)
            .execute(&pool)
            .await
            .unwrap();
    }
    let c = conv(&pool, "d-toctou", None).await;
    kubeclaw_store::conversation::record_kind(&pool, kubeclaw_store::conversation::ConversationId(c), 1)
        .await
        .unwrap();
    sqlx::query("INSERT INTO message (conversation_id, role, content, native_identity) VALUES ($1, 'user', '\"hi\"'::jsonb, 'V1')")
        .bind(c)
        .execute(&pool)
        .await
        .unwrap();
    let turns = Arc::new(TurnControl::default());
    let Entered::Running(held) = turns.enter(
        SlotKey::new("c1", "d-toctou"),
        Admission {
            turn_id: "t-held".into(),
            owner: Owner::new(PrincipalId(Uuid::new_v4()), ""),
            idempotency_key: None,
        },
    ) else {
        panic!("running")
    };
    let addr = spawn_admin(pool.clone(), turns, Duration::from_secs(10)).await;
    let client = reqwest::Client::new();
    let token = root_token(&pool, addr, &client).await;
    set_status(&pool, "victim-t", "disabled").await;
    let req = {
        let client = client.clone();
        let token = token.clone();
        tokio::spawn(async move { erase(&client, addr, &token, "victim-t").await })
    };
    // The erase listed the conversation and now waits for its slot; another person writes in it, then the slot frees.
    tokio::time::sleep(Duration::from_millis(600)).await;
    sqlx::query("INSERT INTO message (conversation_id, role, content, native_identity) VALUES ($1, 'user', '\"hello\"'::jsonb, 'O1')")
        .bind(c)
        .execute(&pool)
        .await
        .unwrap();
    drop(held);
    let r = req.await.unwrap();
    assert_eq!(r.status(), 200);
    let body: Value = r.json().await.unwrap();
    assert_eq!(body["conversations_erased"], 0, "{body}");
    assert_eq!(n(&pool, "SELECT count(*) FROM conversation WHERE id = $1", c).await, 1);
}

/// docs/specs/2026-12-02-v2-governance-docs-tests.md 2: the erase JSON reports `rationale_scrubbed`, the user's audit and approval rows lose
/// their model rationale, and a re-run reports 0. An approval row of the user's own erased conversation is scrubbed by that conversation's
/// erase (its numbers are in the conversation's audit row, not in this count).
#[tokio::test]
async fn erase_scrubs_the_users_rationale_and_reports_the_count_and_a_rerun_reports_zero() {
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "c1").await;
    let victim = seed_local_user(&pool, "victim-r", "correct-horse-battery-313").await;
    conv(&pool, "r-owned", Some(victim)).await;
    sqlx::query(
        "INSERT INTO authz_audit (principal, verb, resource, verdict, reason, rationale, created_at) \
         VALUES ($1, 'invoke', 'tool:t', 'allow', 'ok', 'quotes the user', now())",
    )
    .bind(victim.0)
    .execute(&pool)
    .await
    .unwrap();
    for (turn, conv_ref) in [("t-owned", "r-owned"), ("t-else", "elsewhere")] {
        sqlx::query(
            "INSERT INTO approval_request (id, principal, turn_id, channel_instance, conversation_ref, tool, source, reasons, arguments_sha256, \
                 state, expires_at, decided_at, rationale) \
             VALUES (gen_random_uuid(), $1, $2, 'c1', $3, 'tool', '{}'::jsonb, '[]'::jsonb, 'x', 'approved', now() + interval '1 hour', now(), 'asked about the user')",
        )
        .bind(victim.0)
        .bind(turn)
        .bind(conv_ref)
        .execute(&pool)
        .await
        .unwrap();
    }
    set_status(&pool, "victim-r", "disabled").await;
    let addr = spawn_admin(pool.clone(), Arc::new(TurnControl::default()), Duration::from_secs(10)).await;
    let client = reqwest::Client::new();
    let token = root_token(&pool, addr, &client).await;

    let first = erase(&client, addr, &token, "victim-r").await.json::<Value>().await.unwrap();
    assert_eq!(first["rationale_scrubbed"], 2, "the policy-path-style audit row and the approval row of the other ref: {first}");
    let left: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM authz_audit WHERE principal = $1 AND rationale IS NOT NULL) \
              + (SELECT count(*) FROM approval_request WHERE principal = $1 AND rationale IS NOT NULL)",
    )
    .bind(victim.0)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(left, 0, "the owned conversation's approval row went with that conversation's erase");
    let again = erase(&client, addr, &token, "victim-r").await.json::<Value>().await.unwrap();
    assert_eq!(again["rationale_scrubbed"], 0, "{again}");
}

/// A task-bound direct tool call of `key` bound to `bound` (docs/specs/2027-01-01-v2-task-bound-tool-calls.md), started through the
/// store's one transaction: its own API conversation, task and pending run. `ended`: the call's task and run have ended.
async fn bound_call(pool: &PgPool, key: PrincipalId, bound: &kubeclaw_store::agent_run::BoundTask, ended: bool) -> Uuid {
    use kubeclaw_store::agent_run::{NewRun, RunStatus, StartedBy, TOOL_CALL_PROFILE};
    use kubeclaw_store::registry::API_CHANNEL_INSTANCE;
    use kubeclaw_store::task::{self, CreateOutcome, NewTask};
    let id = Uuid::new_v4();
    let cref = format!("run:{id}");
    let conv = match kubeclaw_store::conversation::create_api_conversation(pool, API_CHANNEL_INSTANCE, &cref, key.0).await.unwrap() {
        kubeclaw_store::conversation::ApiConversation::Created(c) => c,
        other => panic!("{other:?}"),
    };
    let ext = task::agent_external_id(id);
    let new = NewTask {
        chain_depth: 0,
        source: "agent",
        id: Some(id),
        global_cap: Some(100),
        capability: TOOL_CALL_PROFILE,
        external_id: &ext,
        principal: key,
        channel_instance: API_CHANNEL_INSTANCE,
        conversation_ref: &cref,
        conversation_id: conv,
        origin_turn_id: "api:x",
        description: "subagent call with SECRET-ARG",
        deadline_seconds: 600,
        refuse: None,
        origin_tool: Some(task::AGENT_ORIGIN_TOOL),
        parent: None,
        scope_from: Some(bound.task),
        budget: None,
        max_running_per_principal: task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
    };
    let run = NewRun {
        id: Some(id),
        profile: TOOL_CALL_PROFILE.into(),
        mode: "background".into(),
        principal: key.0,
        conversation_id: conv,
        channel_instance_id: API_CHANNEL_INSTANCE.into(),
        conversation_ref: cref.clone(),
        parent_turn_id: "api:x".into(),
        parent_tool_use_id: String::new(),
        task_id: Some(id),
        status: RunStatus::Pending,
        profile_snapshot: json!({"name": TOOL_CALL_PROFILE}),
        effective_tools: json!(["plain"]),
        model: None,
        task_text: "SECRET-ARG".into(),
        chain_depth: 0,
        attachments: vec![],
        started_by: StartedBy::Api,
        started_via: None,
        approval_reachable: false,
        run_depth: 0,
        parent_run_id: None,
        api_key: None,
    };
    let out = task::create_bound_task_with_run(pool, &new, &run, Uuid::new_v4(), Duration::from_secs(60), bound).await.unwrap();
    assert!(matches!(out, CreateOutcome::Created(_)), "{out:?}");
    if ended {
        sqlx::query("UPDATE task SET status = 'cancelled', ended_at = now(), cancelled_by = 'system:x', cancel_reason = 'cancelled' WHERE id = $1")
            .bind(id)
            .execute(pool)
            .await
            .unwrap();
        sqlx::query("UPDATE agent_run SET status = 'cancelled', ended_at = now() WHERE id = $1").bind(id).execute(pool).await.unwrap();
    }
    sqlx::query("INSERT INTO egress_workload (job_id, principal, agent_run_id) VALUES ($1, $2, $3)")
        .bind(Uuid::new_v4())
        .bind(key.0)
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO egress_event (source, scope, entry, dest, reason, count, principal, agent_run_id, first_seen, last_seen) \
         VALUES ('broker', $1, 'scope-other', 'd:443', 'out_of_scope', 1, $2, $3, now(), now())",
    )
    .bind(format!("run:{id}"))
    .bind(key.0)
    .bind(id)
    .execute(pool)
    .await
    .unwrap();
    id
}

#[tokio::test]
async fn erasing_the_subject_erases_calls_bound_to_its_tasks() {
    use kubeclaw_store::task::{self, CreateOutcome, NewTask};
    let (pool, _c) = test_pool().await;
    kubeclaw_store::registry::ensure_api_channel(&pool).await.unwrap();
    insert_channel(&pool, "c1").await;
    let victim = seed_local_user(&pool, "victim", "correct-horse-battery-318").await;
    let key = seed_local_user(&pool, "integration", "correct-horse-battery-319").await;
    let c = kubeclaw_store::conversation::load_or_create_conversation(&pool, "c1", "eng").await.unwrap();
    let engagement = NewTask {
        chain_depth: 0,
        source: "capability",
        id: None,
        global_cap: None,
        capability: "echo",
        external_id: "Eng-1",
        principal: victim,
        channel_instance: "c1",
        conversation_ref: "eng",
        conversation_id: c.0,
        origin_turn_id: "turn-1",
        description: "engagement",
        deadline_seconds: 3600,
        refuse: None,
        origin_tool: None,
        parent: None,
        scope_from: None,
        budget: None,
        max_running_per_principal: task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
    };
    let CreateOutcome::Created(t) = task::create_task(&pool, &engagement).await.unwrap() else { panic!("created") };
    let bound = kubeclaw_store::agent_run::BoundTask { task: t.id.0, subject: victim.0, capability: "echo".into(), external_id: "Eng-1".into() };
    let ended = bound_call(&pool, key, &bound, true).await;
    let running = bound_call(&pool, key, &bound, false).await;
    // The key user's own unbound call: a run of the same shape without the binding.
    let own_conv = conv(&pool, "own", Some(key)).await;
    let own = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO agent_run (id, profile, mode, principal, conversation_id, channel_instance_id, conversation_ref, parent_turn_id, \
            parent_tool_use_id, status, profile_snapshot, effective_tools, task_text, started_by) \
         VALUES ($1, 'kubeclaw-tool-call', 'background', $2, $3, 'c1', 'own', 't', '', 'completed', '{}'::jsonb, '[]'::jsonb, 'x', 'api')",
    )
    .bind(own)
    .bind(key.0)
    .bind(own_conv)
    .execute(&pool)
    .await
    .unwrap();
    let convs: Vec<Uuid> = sqlx::query_scalar("SELECT conversation_id FROM agent_run WHERE subject_principal = $1")
        .bind(victim.0)
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(convs.len(), 2);
    set_status(&pool, "victim", "disabled").await;
    let addr = spawn_admin(pool.clone(), Arc::new(TurnControl::default()), Duration::from_secs(10)).await;
    let client = reqwest::Client::new();
    let token = root_token(&pool, addr, &client).await;
    assert_eq!(erase(&client, addr, &token, "victim").await.status(), reqwest::StatusCode::OK);
    for c in &convs {
        assert_eq!(n(&pool, "SELECT count(*) FROM conversation WHERE id = $1", *c).await, 0, "the call's conversation is erased");
    }
    for id in [ended, running] {
        assert_eq!(n(&pool, "SELECT count(*) FROM agent_run WHERE id = $1", id).await, 0, "the bound run is gone");
        assert_eq!(n(&pool, "SELECT count(*) FROM egress_workload WHERE agent_run_id = $1", id).await, 0, "its egress rows are gone");
        assert_eq!(n(&pool, "SELECT count(*) FROM egress_event WHERE agent_run_id = $1", id).await, 0, "its egress events are gone");
        assert_eq!(n(&pool, "SELECT count(*) FROM task WHERE id = $1 AND status = 'running'", id).await, 0, "its task is not running");
        assert_eq!(
            n(&pool, "SELECT count(*) FROM task WHERE id = $1 AND description LIKE '%SECRET-ARG%'", id).await,
            0,
            "its task is scrubbed"
        );
    }
    assert_eq!(n(&pool, "SELECT count(*) FROM agent_run WHERE id = $1", own).await, 1, "the key user's own call is untouched");
    // A second erase finds nothing of the calls left.
    assert_eq!(erase(&client, addr, &token, "victim").await.status(), reqwest::StatusCode::OK);
    assert_eq!(n(&pool, "SELECT count(*) FROM agent_run WHERE principal = $1", key.0).await, 1);
}
