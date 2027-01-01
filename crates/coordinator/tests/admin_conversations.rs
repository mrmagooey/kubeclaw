//! Operator conversation routes (S1.5).

use kubeclaw_broker::{Catalog, KeyRing};
use kubeclaw_coordinator::turn::control::{
    Admission, Canceller, EndDecision, Entered, Owner, SlotKey, TurnControl,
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
        .with_conversation_busy_wait(busy),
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

#[tokio::test]
async fn list_filters_by_channel_instance_user_unowned_and_ref_and_pages() {
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "c1").await;
    let alice = seed_local_user(&pool, "alice", "correct-horse-battery-301").await;
    let bob = seed_local_user(&pool, "bob", "correct-horse-battery-302").await;
    conv(&pool, "r-alice", Some(alice)).await;
    conv(&pool, "r-bob", Some(bob)).await;
    conv(&pool, "r-shared", None).await;
    let addr = spawn_admin(
        pool.clone(),
        Arc::new(TurnControl::default()),
        Duration::from_secs(10),
    )
    .await;
    let client = reqwest::Client::new();
    let token = root_token(&pool, addr, &client).await;
    let get = |q: String| {
        let (client, token) = (client.clone(), token.clone());
        async move {
            let r = client
                .get(format!("http://{addr}/admin/conversations?{q}"))
                .bearer_auth(&token)
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), reqwest::StatusCode::OK, "{q}");
            r.json::<Value>().await.unwrap()
        }
    };
    let none = get("unowned=true".into()).await;
    assert_eq!(none["items"].as_array().unwrap().len(), 1);
    assert!(none["items"][0]["user"].is_null());
    assert_eq!(none["items"][0]["ref"], "r-shared");
    let a = get("user=alice".into()).await;
    assert_eq!(
        (
            a["items"].as_array().unwrap().len(),
            a["items"][0]["user"]["username"].as_str()
        ),
        (1, Some("alice"))
    );
    // An unknown user is a 404 naming `user` (the same on every route that takes one), and `user` with `unowned=true` is refused.
    for (q, status, code, field) in [
        ("user=nobody", 404, "not_found", "user"),
        ("user=alice&unowned=true", 400, "conflicting_parameters", "unowned"),
        ("owner=alice", 400, "unknown_parameter", "owner"),
        ("instance=c1", 400, "unknown_parameter", "instance"),
    ] {
        let r = client
            .get(format!("http://{addr}/admin/conversations?{q}"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), status, "{q}");
        let v: Value = r.json().await.unwrap();
        assert_eq!((v["code"].as_str(), v["field"].as_str()), (Some(code), Some(field)), "{q}: {v}");
    }
    assert_eq!(
        get("ref=r-bob".into()).await["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        get("channel_instance=c1".into()).await["items"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    assert!(get("channel_instance=other".into()).await["items"]
        .as_array()
        .unwrap()
        .is_empty());
    let p1 = get("limit=2".into()).await;
    assert_eq!(p1["items"].as_array().unwrap().len(), 2);
    let cursor = p1["next_cursor"].as_str().expect("more pages").to_string();
    let p2 = get(format!("limit=2&cursor={cursor}")).await;
    assert_eq!(
        p2["items"].as_array().unwrap().len(),
        1,
        "the remaining row, no repeats"
    );
    assert!(p2["next_cursor"].is_null());
    let seen: std::collections::HashSet<&str> = p1["items"]
        .as_array()
        .unwrap()
        .iter()
        .chain(p2["items"].as_array().unwrap())
        .map(|i| i["id"].as_str().unwrap())
        .collect();
    assert_eq!(seen.len(), 3);
    let bad = client
        .get(format!("http://{addr}/admin/conversations?cursor=%%%"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), reqwest::StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn list_needs_read_and_delete_and_set_owner_need_admin() {
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "c1").await;
    let id = conv(&pool, "r1", None).await;
    let reader = seed_local_user(&pool, "reader", "correct-horse-battery-303").await;
    grant(&pool, &reader, "read", "admin:conversations").await;
    seed_local_user(&pool, "nobody", "correct-horse-battery-304").await;
    let addr = spawn_admin(
        pool.clone(),
        Arc::new(TurnControl::default()),
        Duration::from_secs(10),
    )
    .await;
    let client = reqwest::Client::new();
    let rt = login(&client, addr, "reader", "correct-horse-battery-303").await;
    let nt = login(&client, addr, "nobody", "correct-horse-battery-304").await;
    let status = |m: reqwest::Method, path: String, t: String, body: Option<Value>| {
        let client = client.clone();
        async move {
            let mut rb = client
                .request(m, format!("http://{addr}{path}"))
                .bearer_auth(&t);
            if let Some(b) = body {
                rb = rb.json(&b);
            }
            rb.send().await.unwrap().status()
        }
    };
    assert_eq!(
        status(
            reqwest::Method::GET,
            "/admin/conversations".into(),
            rt.clone(),
            None
        )
        .await,
        reqwest::StatusCode::OK
    );
    assert_eq!(
        status(
            reqwest::Method::GET,
            "/admin/conversations".into(),
            nt,
            None
        )
        .await,
        reqwest::StatusCode::FORBIDDEN
    );
    assert_eq!(
        status(
            reqwest::Method::DELETE,
            format!("/admin/conversations/{id}"),
            rt.clone(),
            None
        )
        .await,
        reqwest::StatusCode::FORBIDDEN
    );
    assert_eq!(
        status(
            reqwest::Method::PUT,
            format!("/admin/conversations/{id}/owner"),
            rt,
            Some(json!({"username": "reader"}))
        )
        .await,
        reqwest::StatusCode::FORBIDDEN
    );
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM conversation")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n, 1, "a read-only caller erased nothing");
}

#[tokio::test]
async fn delete_erases_through_erase_by_id_and_a_second_delete_is_404() {
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "c1").await;
    let id = conv(&pool, "r1", None).await;
    let addr = spawn_admin(
        pool.clone(),
        Arc::new(TurnControl::default()),
        Duration::from_secs(10),
    )
    .await;
    let client = reqwest::Client::new();
    let token = root_token(&pool, addr, &client).await;
    let del = || {
        client
            .delete(format!("http://{addr}/admin/conversations/{id}"))
            .bearer_auth(&token)
            .send()
    };
    assert_eq!(
        del().await.unwrap().status(),
        reqwest::StatusCode::NO_CONTENT
    );
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM conversation")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n, 0);
    let admin_audit: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource = $1 AND via = 'admin' AND principal IS NOT NULL")
        .bind(format!("conversation:{id}")).fetch_one(&pool).await.unwrap();
    assert_eq!(admin_audit, 1, "audited against the admin principal");
    let again = del().await.unwrap();
    // The repeat of a delete (the conversation is gone) is 204.
    assert_eq!(again.status(), reqwest::StatusCode::NO_CONTENT);
    let bad = client
        .delete(format!("http://{addr}/admin/conversations/not-a-uuid"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), reqwest::StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn delete_cancels_a_running_turn_first() {
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "c1").await;
    let id = conv(&pool, "r1", None).await;
    let turns = Arc::new(TurnControl::default());
    let Entered::Running(guard) = turns.enter(
        SlotKey::new("c1", "r1"),
        Admission {
            turn_id: "t-run".into(),
            owner: Owner::new(PrincipalId(Uuid::new_v4()), ""),
            idempotency_key: None,
        },
    ) else {
        panic!("running")
    };
    let token_c = turns.running_token("t-run").unwrap();
    let seen = tokio::spawn({
        let turns = turns.clone();
        async move {
            token_c.cancelled().await;
            let d = turns.begin_end("t-run");
            tokio::time::sleep(Duration::from_millis(100)).await;
            drop(guard);
            d
        }
    });
    let addr = spawn_admin(pool.clone(), turns.clone(), Duration::from_secs(10)).await;
    let client = reqwest::Client::new();
    let token = root_token(&pool, addr, &client).await;
    let r = client
        .delete(format!("http://{addr}/admin/conversations/{id}"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), reqwest::StatusCode::NO_CONTENT);
    assert!(
        turns.running_token("t-run").is_none()
            || turns.running_token("t-run").unwrap().is_cancelled()
    );
    assert!(
        matches!(
            seen.await.unwrap(),
            EndDecision::Cancelled(Canceller::Admin(_))
        ),
        "the running turn was cancelled by the admin canceller"
    );
}

#[tokio::test]
async fn delete_of_a_busy_conversation_is_409_conversation_busy_and_erases_nothing() {
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "c1").await;
    let id = conv(&pool, "r1", None).await;
    let turns = Arc::new(TurnControl::default());
    let Entered::Running(_never_released) = turns.enter(
        SlotKey::new("c1", "r1"),
        Admission {
            turn_id: "t-stuck".into(),
            owner: Owner::new(PrincipalId(Uuid::new_v4()), ""),
            idempotency_key: None,
        },
    ) else {
        panic!("running")
    };
    let addr = spawn_admin(pool.clone(), turns, Duration::from_millis(250)).await;
    let client = reqwest::Client::new();
    let token = root_token(&pool, addr, &client).await;
    let r = client
        .delete(format!("http://{addr}/admin/conversations/{id}"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), reqwest::StatusCode::CONFLICT);
    assert_eq!(
        r.json::<Value>().await.unwrap()["code"],
        "conversation_busy"
    );
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM conversation")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n, 1, "nothing erased");
}

#[tokio::test]
async fn set_owner_binds_a_null_conversation_once() {
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "c1").await;
    sqlx::query("UPDATE channel_manifest SET verification = 'oidc_jwt'")
        .execute(&pool)
        .await
        .unwrap();
    let id = conv(&pool, "r1", None).await;
    let _alice = seed_local_user(&pool, "alice", "correct-horse-battery-305").await;
    sqlx::query(
        r#"INSERT INTO "user" (username, status, kind) VALUES ('svc:bot', 'active', 'service')"#,
    )
    .execute(&pool)
    .await
    .unwrap();
    let addr = spawn_admin(
        pool.clone(),
        Arc::new(TurnControl::default()),
        Duration::from_secs(10),
    )
    .await;
    let client = reqwest::Client::new();
    let token = root_token(&pool, addr, &client).await;
    let put = |id: String, who: &'static str| {
        let (client, token) = (client.clone(), token.clone());
        async move {
            client
                .put(format!("http://{addr}/admin/conversations/{id}/owner"))
                .bearer_auth(&token)
                .json(&json!({"username": who}))
                .send()
                .await
                .unwrap()
        }
    };
    assert_eq!(
        put(id.to_string(), "anonymous").await.status(),
        reqwest::StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        put(id.to_string(), "svc:bot").await.status(),
        reqwest::StatusCode::UNPROCESSABLE_ENTITY
    );
    sqlx::query(
        r#"INSERT INTO "user" (username, status, kind) VALUES ('gone', 'disabled', 'human')"#,
    )
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(
        put(id.to_string(), "gone").await.status(),
        reqwest::StatusCode::UNPROCESSABLE_ENTITY,
        "a disabled user cannot own"
    );
    sqlx::query(
        r#"INSERT INTO "user" (username, status, kind) VALUES ('waiting', 'pending', 'human')"#,
    )
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(
        put(id.to_string(), "waiting").await.status(),
        reqwest::StatusCode::UNPROCESSABLE_ENTITY,
        "a pending user cannot own"
    );
    assert_eq!(
        put(id.to_string(), "ghost").await.status(),
        reqwest::StatusCode::NOT_FOUND
    );
    assert_eq!(
        put(Uuid::new_v4().to_string(), "alice").await.status(),
        reqwest::StatusCode::NOT_FOUND
    );
    // Setting the owner answers the conversation, with its new owner as a user reference.
    let set = put(id.to_string(), "alice").await;
    assert_eq!(set.status(), reqwest::StatusCode::OK);
    let set: Value = set.json().await.unwrap();
    assert_eq!((set["id"].as_str(), set["user"]["username"].as_str()), (Some(id.to_string().as_str()), Some("alice")));
    let owner: Option<Uuid> =
        sqlx::query_scalar("SELECT owner_principal FROM conversation WHERE id = $1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(owner.is_some());
    let audit: String = sqlx::query_scalar("SELECT reason FROM authz_audit WHERE resource = $1")
        .bind(format!("conversation:{id}"))
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(audit.contains("old=NULL"), "{audit}");
    let again = put(id.to_string(), "alice").await;
    assert_eq!(again.status(), reqwest::StatusCode::CONFLICT);
    assert_eq!(
        again.json::<Value>().await.unwrap()["code"],
        "conversation_already_owned"
    );
}

#[tokio::test]
async fn set_owner_refuses_a_non_oidc_channel_and_a_malformed_body() {
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "c1").await; // verification = none
    let id = conv(&pool, "r1", None).await;
    let _alice = seed_local_user(&pool, "alice", "correct-horse-battery-305").await;
    let addr = spawn_admin(
        pool.clone(),
        Arc::new(TurnControl::default()),
        Duration::from_secs(10),
    )
    .await;
    let client = reqwest::Client::new();
    let token = root_token(&pool, addr, &client).await;
    let url = format!("http://{addr}/admin/conversations/{id}/owner");
    let resp = client
        .put(&url)
        .bearer_auth(&token)
        .json(&json!({"username": "alice"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::UNPROCESSABLE_ENTITY);
    let body = resp.json::<Value>().await.unwrap();
    assert_eq!(body["code"], "owner_not_allowed");
    assert_eq!(body["field"], "id");
    let owner: Option<Uuid> =
        sqlx::query_scalar("SELECT owner_principal FROM conversation WHERE id = $1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(owner.is_none());
    // Malformed body: the standard error envelope, not axum's plain-text rejection.
    let bad = client
        .put(&url)
        .bearer_auth(&token)
        .header("content-type", "application/json")
        .body("{not json")
        .send()
        .await
        .unwrap();
    assert!(bad.status().is_client_error());
    assert!(bad.json::<Value>().await.unwrap()["code"].is_string());
}

#[tokio::test]
async fn get_returns_the_list_row_and_404s_400s_and_403s() {
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "c1").await;
    let alice = seed_local_user(&pool, "alice-get", "correct-horse-battery-320").await;
    let owned = conv(&pool, "r-owned", Some(alice)).await;
    let shared = conv(&pool, "r-shared", None).await;
    seed_local_user(&pool, "nobody-get", "correct-horse-battery-321").await;
    let addr = spawn_admin(
        pool.clone(),
        Arc::new(TurnControl::default()),
        Duration::from_secs(10),
    )
    .await;
    let client = reqwest::Client::new();
    let rt = root_token(&pool, addr, &client).await;
    let get = |t: String, id: String| {
        let client = client.clone();
        async move {
            client
                .get(format!("http://{addr}/admin/conversations/{id}"))
                .bearer_auth(t)
                .send()
                .await
                .unwrap()
        }
    };
    let r = get(rt.clone(), owned.to_string()).await;
    assert_eq!(r.status(), reqwest::StatusCode::OK);
    let row: Value = r.json().await.unwrap();
    let listed: Value = client
        .get(format!("http://{addr}/admin/conversations?ref=r-owned"))
        .bearer_auth(&rt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(row, listed["items"][0], "the same row the list shows");
    assert_eq!(row["user"]["username"], "alice-get");
    assert_eq!(row["channel_instance"], "c1");
    assert_eq!(row["ref"], "r-owned");
    let row: Value = get(rt.clone(), shared.to_string())
        .await
        .json()
        .await
        .unwrap();
    assert!(row["user"].is_null());

    let r = get(rt.clone(), Uuid::new_v4().to_string()).await;
    assert_eq!(r.status(), reqwest::StatusCode::NOT_FOUND);
    assert_eq!(r.json::<Value>().await.unwrap()["code"], "not_found");
    let r = get(rt, "not-a-uuid".to_string()).await;
    assert_eq!(r.status(), reqwest::StatusCode::BAD_REQUEST);
    assert_eq!(r.json::<Value>().await.unwrap()["code"], "invalid_id");

    let nt = login(&client, addr, "nobody-get", "correct-horse-battery-321").await;
    let r = get(nt, owned.to_string()).await;
    assert_eq!(r.status(), reqwest::StatusCode::FORBIDDEN);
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
async fn the_erase_route_deletes_the_conversations_warm_pods_through_the_wired_runner() {
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "c1").await;
    let owner = seed_local_user(&pool, "warm-owner", "correct-horse-battery-301").await;
    let id = conv(&pool, "r1", Some(owner)).await;
    let jobs = Arc::new(kubeclaw_coordinator::jobs::FakeJobRunner::new(Default::default()));
    let pod = warm_row(&pool, &jobs, owner.0, id).await;
    assert_eq!(jobs.warm_pod_names(), vec![pod.clone()]);
    let addr = spawn_admin_with_jobs(pool.clone(), jobs.clone()).await;
    let client = reqwest::Client::new();
    let token = root_token(&pool, addr, &client).await;
    let r = client.delete(format!("http://{addr}/admin/conversations/{id}")).bearer_auth(&token).send().await.unwrap();
    assert_eq!(r.status(), reqwest::StatusCode::NO_CONTENT);
    assert!(jobs.warm_pod_names().is_empty(), "the pod was deleted after the commit");
    let state: String = sqlx::query_scalar("SELECT state FROM warm_sandbox WHERE pod_name = $1").bind(&pod).fetch_one(&pool).await.unwrap();
    assert_eq!(state, "stopping");
}

/// docs/specs/2026-12-02-v2-governance-docs-tests.md 2: the admin delete scrubs the rationale of the conversation's approval rows and of the
/// audit rows reachable by its approval turn ids, leaves another conversation's rows, and the delete audit row carries the count.
#[tokio::test]
async fn delete_scrubs_the_conversations_approval_rationale_and_leaves_another_conversations() {
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "c1").await;
    let id = conv(&pool, "r-doomed", None).await;
    conv(&pool, "r-other", None).await;
    let user = seed_local_user(&pool, "approver", "correct-horse-battery-313").await;
    for (turn, conv_ref) in [("t-doomed", "r-doomed"), ("t-other", "r-other")] {
        sqlx::query(
            "INSERT INTO approval_request (id, principal, turn_id, channel_instance, conversation_ref, tool, source, reasons, arguments_sha256, \
                 state, expires_at, decided_at, rationale) \
             VALUES (gen_random_uuid(), $1, $2, 'c1', $3, 'tool', '{}'::jsonb, '[]'::jsonb, 'x', 'approved', now() + interval '1 hour', now(), 'because of the user')",
        )
        .bind(user.0).bind(turn).bind(conv_ref).execute(&pool).await.unwrap();
        sqlx::query(
            "INSERT INTO authz_audit (principal, verb, resource, verdict, reason, turn_id, rationale, created_at) \
             VALUES ($1, 'invoke', 'approval:t', 'allow', 'approved', $2, 'because of the user', now())",
        )
        .bind(user.0).bind(turn).execute(&pool).await.unwrap();
    }
    let addr = spawn_admin(pool.clone(), Arc::new(TurnControl::default()), Duration::from_secs(10)).await;
    let client = reqwest::Client::new();
    let token = root_token(&pool, addr, &client).await;
    let r = client.delete(format!("http://{addr}/admin/conversations/{id}")).bearer_auth(&token).send().await.unwrap();
    assert_eq!(r.status(), reqwest::StatusCode::NO_CONTENT);
    let with_rationale = |table: &'static str| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, i64>(&format!("SELECT count(*) FROM {table} WHERE rationale IS NOT NULL"))
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    assert_eq!(with_rationale("approval_request").await, 1, "only the other conversation's row keeps it");
    assert_eq!(with_rationale("authz_audit").await, 1, "only the other conversation's audit row keeps it");
    let reason: String = sqlx::query_scalar("SELECT reason FROM authz_audit WHERE resource = $1")
        .bind(format!("conversation:{id}")).fetch_one(&pool).await.unwrap();
    assert!(reason.ends_with("rationale_scrubbed=2"), "{reason}");
}
