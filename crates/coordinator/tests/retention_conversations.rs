//! Conversation retention, hold and preview (docs/specs/2026-12-01-v2-data-governance.md sections 6.1-6.5, 14; plan T2): the
//! coordinator-side pass ([`run_conversation_pass`]), `PUT /admin/conversations/:id/hold`, `GET /admin/retention/conversations/preview`
//! and the channel instance's `conversation_retention_days`. Real Postgres, fake job runner.

mod common;

use argon2::password_hash::rand_core::OsRng;
use argon2::password_hash::{PasswordHasher, SaltString};
use argon2::Argon2;
use common::{grant_role, http_login, insert_channel, spawn_admin_server_tuned, test_deps};
use kubeclaw_coordinator::jobs::{FakeJobRunner, VolumeSpec};
use kubeclaw_coordinator::retention::{
    deleted_total, run_conversation_pass, ConversationOptions, ConversationReport,
};
use kubeclaw_coordinator::turn::control::{Admission, Owner, SlotKey, TurnControl};
use kubeclaw_coordinator::turn::TurnDeps;
use kubeclaw_store::conversation::{
    append_message, claim_or_load, set_hold, Claimed, ConversationId, SetHold,
};
use kubeclaw_store::volume::{self as vol, Caps, VolumeClass};
use kubeclaw_store::{PrincipalId, ANONYMOUS_PRINCIPAL};
use serde_json::{json, Value};
use sqlx::PgPool;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

/// The retention counter is a process-global static: the tests that run a pass take this lock so a delta is theirs alone.
static PASS_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct W {
    pool: PgPool,
    deps: Arc<TurnDeps>,
    jobs: Arc<FakeJobRunner>,
    _g: kubeclaw_test_support::Guard,
}

async fn world() -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "c1").await;
    let jobs = Arc::new(FakeJobRunner::new(Default::default()));
    let mut deps = test_deps(pool.clone());
    deps.jobs = jobs.clone();
    W {
        pool,
        deps: Arc::new(deps),
        jobs,
        _g: g,
    }
}

async fn more_instance(pool: &PgPool, id: &str, days: Option<i32>) {
    sqlx::query("INSERT INTO channel_instance (id, type, config, conversation_retention_days) VALUES ($1, 'test-channel', '{}'::jsonb, $2)")
        .bind(id)
        .bind(days)
        .execute(pool)
        .await
        .unwrap();
}

async fn set_days(pool: &PgPool, id: &str, days: Option<i32>) {
    sqlx::query("UPDATE channel_instance SET conversation_retention_days = $2 WHERE id = $1")
        .bind(id)
        .bind(days)
        .execute(pool)
        .await
        .unwrap();
}

/// A conversation with two messages whose newest is `idle_days` old (`conversation.created_at` is older still).
async fn conv(pool: &PgPool, instance: &str, r: &str, idle_days: i32) -> Uuid {
    let Claimed::Owned(row) = claim_or_load(pool, instance, r, ANONYMOUS_PRINCIPAL, false)
        .await
        .unwrap()
    else {
        panic!("owned")
    };
    let id = row.id.0;
    for (role, text) in [("user", "hello"), ("assistant", "hi")] {
        append_message(
            pool,
            ConversationId(id),
            role,
            &json!([{"type": "text", "text": text}]),
            None,
        )
        .await
        .unwrap();
    }
    backdate(pool, id, idle_days).await;
    id
}

async fn backdate(pool: &PgPool, id: Uuid, days: i32) {
    sqlx::query(
        "UPDATE conversation SET created_at = now() - make_interval(days => $2 + 1) WHERE id = $1",
    )
    .bind(id)
    .bind(days)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("UPDATE message SET created_at = now() - make_interval(days => $2) WHERE conversation_id = $1").bind(id).bind(days).execute(pool).await.unwrap();
}

async fn exists(pool: &PgPool, id: Uuid) -> bool {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM conversation WHERE id = $1)")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn messages(pool: &PgPool, id: Uuid) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM message WHERE conversation_id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn pass(w: &W, default_days: u32) -> ConversationReport {
    run_conversation_pass(
        &w.deps,
        default_days,
        ConversationOptions::PRODUCTION,
        &|| false,
    )
    .await
}

async fn audit(
    pool: &PgPool,
    resource: &str,
) -> Vec<(Option<Uuid>, String, String, Option<String>)> {
    sqlx::query_as(
        "SELECT principal, verb, reason, via FROM authz_audit WHERE resource = $1 ORDER BY id",
    )
    .bind(resource)
    .fetch_all(pool)
    .await
    .unwrap()
}

// ---------------------------------------------------------------- the pass

#[tokio::test]
async fn the_default_zero_keeps_everything() {
    let _l = PASS_LOCK.lock().await;
    let w = world().await;
    let c = conv(&w.pool, "c1", "old", 1000).await;
    let r = pass(&w, 0).await;
    assert_eq!(r, ConversationReport::default(), "nothing is even examined");
    assert!(exists(&w.pool, c).await);
}

#[tokio::test]
async fn an_idle_conversation_is_erased_with_the_full_erase_semantics_and_a_recent_one_stays() {
    let _l = PASS_LOCK.lock().await;
    let w = world().await;
    let idle = conv(&w.pool, "c1", "idle", 40).await;
    let recent = conv(&w.pool, "c1", "recent", 5).await;
    // A warm sandbox pod and a managed volume of the idle conversation, deleted after the commit.
    let user = common::insert_user(&w.pool, "owner").await;
    let pod = warm_row(&w.pool, &w.jobs, user.0, idle).await;
    let pvc = volume_row(&w, user, idle).await;
    assert_eq!(w.jobs.warm_pod_names(), std::slice::from_ref(&pod));

    let before = deleted_total("conversation");
    let r = pass(&w, 30).await;
    assert_eq!(
        (
            r.examined,
            r.erased,
            r.busy,
            r.open_work,
            r.changed,
            r.failed
        ),
        (1, 1, 0, 0, 0, 0),
        "{r:?}"
    );

    assert!(!exists(&w.pool, idle).await);
    assert_eq!(messages(&w.pool, idle).await, 0, "messages are gone");
    assert!(exists(&w.pool, recent).await);
    assert_eq!(messages(&w.pool, recent).await, 2);
    assert_eq!(deleted_total("conversation") - before, 1);

    let rows = audit(&w.pool, &format!("conversation:{idle}")).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(
        (rows[0].0, rows[0].1.as_str(), rows[0].3.as_deref()),
        (None, "admin", Some("retention"))
    );
    assert!(
        rows[0]
            .2
            .starts_with("conversation erased by retention policy (idle > 30 days): messages=2"),
        "{}",
        rows[0].2
    );

    assert!(
        w.jobs.warm_pod_names().is_empty(),
        "the warm pod was deleted after the commit"
    );
    assert_eq!(
        w.jobs.volume_deletes(),
        [pvc],
        "the managed volume's PVC was deleted after the commit"
    );

    // A second pass finds nothing more.
    let r = pass(&w, 30).await;
    assert_eq!((r.examined, r.erased), (0, 0));
}

#[tokio::test]
async fn a_message_after_the_cutoff_keeps_a_conversation_whatever_its_age() {
    let _l = PASS_LOCK.lock().await;
    let w = world().await;
    let c = conv(&w.pool, "c1", "chatty", 100).await;
    sqlx::query("UPDATE message SET created_at = now() - interval '1 day' WHERE id = (SELECT max(id) FROM message WHERE conversation_id = $1)").bind(c).execute(&w.pool).await.unwrap();
    let r = pass(&w, 30).await;
    assert_eq!((r.examined, r.erased), (0, 0));
    assert!(exists(&w.pool, c).await);
}

#[tokio::test]
async fn a_running_turn_is_not_cancelled_and_its_conversation_is_skipped_then_erased_once_free() {
    let _l = PASS_LOCK.lock().await;
    let w = world().await;
    let c = conv(&w.pool, "c1", "busy", 40).await;
    let user = common::insert_user(&w.pool, "talker").await;
    let guard = w
        .deps
        .turn_control
        .try_start(
            SlotKey::new("c1", "busy"),
            Admission {
                turn_id: "t-running".into(),
                owner: Owner::new(user, ""),
                idempotency_key: None,
            },
        )
        .expect("the slot is free");
    let token = w
        .deps
        .turn_control
        .running_token("t-running")
        .expect("running");

    let r = pass(&w, 30).await;
    assert_eq!((r.examined, r.erased, r.busy), (1, 0, 1), "{r:?}");
    assert_eq!(r.skipped, [(c, "busy")]);
    assert!(
        !token.is_cancelled(),
        "retention never cancels a running turn"
    );
    assert!(exists(&w.pool, c).await);
    assert_eq!(messages(&w.pool, c).await, 2);

    drop(guard);
    let r = pass(&w, 30).await;
    assert_eq!((r.examined, r.erased, r.busy), (1, 1, 0), "{r:?}");
    assert!(!exists(&w.pool, c).await);
}

#[tokio::test]
async fn open_work_skips_the_conversation_for_the_pass() {
    let _l = PASS_LOCK.lock().await;
    let w = world().await;
    let user = common::insert_user(&w.pool, "worker").await;
    let approval = conv(&w.pool, "c1", "approval", 40).await;
    let task = conv(&w.pool, "c1", "task", 40).await;
    let run = conv(&w.pool, "c1", "run", 40).await;
    let free = conv(&w.pool, "c1", "free", 40).await;
    sqlx::query(
        "INSERT INTO approval_request (id, principal, turn_id, channel_instance, conversation_ref, tool, source, reasons, arguments_sha256, state, expires_at) \
         VALUES (gen_random_uuid(), $1, 't', 'c1', 'approval', 'tool', '{}'::jsonb, '[]'::jsonb, 'x', 'pending', now() + interval '1 hour')",
    )
    .bind(user.0)
    .execute(&w.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO task (source, capability, external_id, external_key, principal, channel_instance_id, conversation_ref, conversation_id, origin_turn_id, description, deadline_at) \
         VALUES ('capability', 'cap', 'k', 'k', $1, 'c1', 'task', $2, 't0', 'd', now() + interval '1 hour')",
    )
    .bind(user.0)
    .bind(task)
    .execute(&w.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO agent_run (id, profile, mode, principal, conversation_id, channel_instance_id, conversation_ref, parent_turn_id, parent_tool_use_id, status, profile_snapshot, effective_tools, task_text) \
         VALUES (gen_random_uuid(), 'general', 'foreground', $1, $2, 'c1', 'run', 't', 'u', 'waiting', '{}', '[]', '')",
    )
    .bind(user.0)
    .bind(run)
    .execute(&w.pool)
    .await
    .unwrap();

    let r = pass(&w, 30).await;
    assert_eq!(
        (r.examined, r.erased, r.busy, r.open_work),
        (4, 1, 0, 3),
        "{r:?}"
    );
    for c in [approval, task, run] {
        assert!(exists(&w.pool, c).await);
        assert!(r.skipped.contains(&(c, "open_work")), "{r:?}");
    }
    assert!(!exists(&w.pool, free).await, "the free one still went");
}

#[tokio::test]
async fn a_held_conversation_is_skipped_and_never_selected() {
    let _l = PASS_LOCK.lock().await;
    let w = world().await;
    let held = conv(&w.pool, "c1", "held", 40).await;
    let other = conv(&w.pool, "c1", "other", 40).await;
    let admin = common::insert_user(&w.pool, "holder").await;
    assert_eq!(
        set_hold(&w.pool, held, true, admin).await.unwrap(),
        SetHold::Changed
    );
    let r = pass(&w, 30).await;
    assert_eq!(
        (r.examined, r.erased),
        (1, 1),
        "the held one is not even a candidate: {r:?}"
    );
    assert!(exists(&w.pool, held).await);
    assert!(!exists(&w.pool, other).await);
    // Lifting the hold makes it eligible again.
    set_hold(&w.pool, held, false, admin).await.unwrap();
    let r = pass(&w, 30).await;
    assert_eq!(r.erased, 1);
    assert!(!exists(&w.pool, held).await);
}

#[tokio::test]
async fn the_instance_override_beats_the_deployment_default_in_both_directions_and_zero_keeps() {
    let _l = PASS_LOCK.lock().await;
    let w = world().await; // c1: no override
    more_instance(&w.pool, "short", Some(10)).await;
    more_instance(&w.pool, "long", Some(100)).await;
    more_instance(&w.pool, "keep", Some(0)).await;
    let (c1, short, long, keep) = (
        conv(&w.pool, "c1", "r", 40).await,
        conv(&w.pool, "short", "r", 40).await,
        conv(&w.pool, "long", "r", 40).await,
        conv(&w.pool, "keep", "r", 4000).await,
    );
    let r = pass(&w, 30).await;
    assert_eq!(r.erased, 2, "{r:?}");
    assert!(
        !exists(&w.pool, c1).await,
        "no override: the default 30 applies to 40 days idle"
    );
    assert!(!exists(&w.pool, short).await, "10 < 40");
    assert!(
        exists(&w.pool, long).await,
        "100 > 40: a longer override keeps it"
    );
    assert!(exists(&w.pool, keep).await, "0 keeps whatever the default");

    // With the default 0 only the overrides apply.
    let w2 = world().await;
    more_instance(&w2.pool, "short", Some(10)).await;
    let (a, b) = (
        conv(&w2.pool, "c1", "r", 400).await,
        conv(&w2.pool, "short", "r", 40).await,
    );
    let r = pass(&w2, 0).await;
    assert_eq!(r.erased, 1, "{r:?}");
    assert!(exists(&w2.pool, a).await && !exists(&w2.pool, b).await);
}

#[tokio::test]
async fn batches_are_capped_and_a_shutdown_stops_the_pass_between_conversations() {
    let _l = PASS_LOCK.lock().await;
    let w = world().await;
    let mut ids = vec![];
    for i in 0..6 {
        ids.push(conv(&w.pool, "c1", &format!("r{i}"), 40 + i).await);
    }
    let opts = ConversationOptions {
        batch: 2,
        max_batches: 2,
    };
    let r = run_conversation_pass(&w.deps, 30, opts, &|| false).await;
    assert_eq!((r.examined, r.erased), (4, 4), "2 batches of 2: {r:?}");
    // Oldest first: the four oldest went.
    for (i, id) in ids.iter().enumerate() {
        assert_eq!(exists(&w.pool, *id).await, i < 2, "r{i}");
    }

    // A stop request before the first conversation ends the pass at once.
    let r = run_conversation_pass(&w.deps, 30, ConversationOptions::PRODUCTION, &|| true).await;
    assert_eq!((r.stopped, r.examined, r.erased), (true, 0, 0), "{r:?}");
    // A stop after one conversation: exactly one is erased.
    let calls = std::sync::atomic::AtomicU32::new(0);
    let r = run_conversation_pass(&w.deps, 30, ConversationOptions::PRODUCTION, &|| {
        calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) >= 1
    })
    .await;
    assert_eq!((r.stopped, r.erased), (true, 1), "{r:?}");
    assert!(
        exists(&w.pool, ids[0]).await ^ exists(&w.pool, ids[1]).await,
        "one of the last two is left"
    );
}

#[tokio::test]
async fn a_keep_override_selects_nothing_even_when_the_default_would() {
    let _l = PASS_LOCK.lock().await;
    let w = world().await;
    more_instance(&w.pool, "flip", Some(10)).await;
    let c = conv(&w.pool, "flip", "r", 40).await;
    // A keep (0) override beats the default: the conversation is not even a candidate.
    set_days(&w.pool, "flip", Some(0)).await;
    let r = pass(&w, 30).await;
    assert_eq!((r.examined, r.erased), (0, 0));
    assert!(exists(&w.pool, c).await);
}

// ---------------------------------------------------------------- fixtures for the post-commit steps

async fn warm_row(pool: &PgPool, jobs: &FakeJobRunner, principal: Uuid, conv: Uuid) -> String {
    use kubeclaw_coordinator::jobs::{WarmPhase, WarmPodSpec, WorkSource};
    use kubeclaw_store::warm_sandbox::{start_row, Caps, NewWarm};
    let id = Uuid::new_v4();
    let pod = format!("kc-warm-{}", &id.simple().to_string()[..12]);
    start_row(
        pool,
        &NewWarm {
            id,
            sandbox: "box",
            principal,
            conversation_id: conv,
            task_id: None,
            pod_name: &pod,
            fingerprint: "fp",
            lifetime: Duration::from_secs(3600),
        },
        Caps {
            per_principal: 5,
            task_per_principal: 5,
            total: 50,
        },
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
        WarmPodSpec {
            pod_name: pod.clone(),
            warm_id: id,
            tool: entry.job_row("/", 60),
            lifetime: Duration::from_secs(3600),
            work: WorkSource::EmptyDir,
            mounts: Vec::new(),
            // unscoped: warm pod spec fixture
            scope: kubeclaw_broker::ScopeClaim::Unscoped,
            egress_admitted: None,
        },
        WarmPhase::Running,
        chrono::Utc::now(),
    );
    pod
}

/// A provisioned managed volume of `principal` bound to `conv`, with its PVC in the fake; returns the PVC name.
async fn volume_row(w: &W, principal: PrincipalId, conv: Uuid) -> String {
    vol::put_class(
        &w.pool,
        &VolumeClass {
            name: "scratch".into(),
            scope: "conversation".into(),
            size_mib: Some(128),
            storage_class: None,
            idle_days: Some(30),
            claim: None,
            description: String::new(),
            retain_seconds: 0,
        },
    )
    .await
    .unwrap();
    let me = Uuid::new_v4();
    let row = vol::create_instance(
        &w.pool,
        Uuid::new_v4(),
        "scratch",
        principal.0,
        Some(conv),
        None,
        Caps {
            per_principal: 10,
            principal_mib: 10_000,
            total: 100,
        },
        me,
        Duration::from_secs(60),
    )
    .await
    .unwrap();
    assert!(vol::mark_provisioned(&w.pool, row.id, me).await.unwrap());
    assert!(vol::release(&w.pool, row.id, me).await.unwrap());
    let row = vol::get_instance(&w.pool, row.id).await.unwrap().unwrap();
    use kubeclaw_coordinator::jobs::JobRunner;
    w.jobs
        .volume_create(&VolumeSpec {
            pvc_name: row.pvc_name.clone(),
            volume_id: row.id,
            class: "scratch".into(),
            size_mib: 128,
            storage_class: None,
        })
        .await
        .unwrap();
    assert!(w.jobs.pvc(&row.pvc_name).is_some());
    row.pvc_name
}

// ---------------------------------------------------------------- admin routes

struct A {
    addr: std::net::SocketAddr,
    client: reqwest::Client,
    token: String,
    pool: PgPool,
}

impl A {
    async fn send(&self, method: reqwest::Method, path: &str, body: Option<Value>) -> (u16, Value) {
        send_as(&self.client, self.addr, &self.token, method, path, body).await
    }
    async fn get(&self, path: &str) -> (u16, Value) {
        self.send(reqwest::Method::GET, path, None).await
    }
    async fn put(&self, path: &str, body: Value) -> (u16, Value) {
        self.send(reqwest::Method::PUT, path, Some(body)).await
    }
}

async fn send_as(
    client: &reqwest::Client,
    addr: std::net::SocketAddr,
    token: &str,
    method: reqwest::Method,
    path: &str,
    body: Option<Value>,
) -> (u16, Value) {
    let mut req = client
        .request(method, format!("http://{addr}{path}"))
        .bearer_auth(token);
    if let Some(b) = body {
        req = req.json(&b);
    }
    let r = req.send().await.unwrap();
    let status = r.status().as_u16();
    (status, r.json::<Value>().await.unwrap_or(Value::Null))
}

async fn user_token(
    pool: &PgPool,
    addr: std::net::SocketAddr,
    name: &str,
    grants: &[(&str, &str)],
) -> String {
    let salt = SaltString::generate(&mut OsRng);
    let hash = Argon2::default()
        .hash_password(b"retention password 123", &salt)
        .unwrap()
        .to_string();
    let id: Uuid = sqlx::query_scalar(r#"INSERT INTO "user" (username, status, password_hash) VALUES ($1, 'active', $2) RETURNING id"#)
        .bind(name)
        .bind(&hash)
        .fetch_one(pool)
        .await
        .unwrap();
    for (verb, resource) in grants {
        grant_role(pool, "user", &id.to_string(), verb, resource).await;
    }
    http_login(addr, name, "retention password 123").await
}

async fn admin(default_days: u32) -> (A, kubeclaw_test_support::Guard) {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "c1").await;
    let addr = spawn_admin_server_tuned(pool.clone(), Arc::new(TurnControl::default()), move |s| {
        s.with_conversation_retention_days(default_days)
    })
    .await;
    let token = user_token(&pool, addr, "root", &[("admin", "admin:*")]).await;
    (
        A {
            addr,
            client: reqwest::Client::new(),
            token,
            pool,
        },
        g,
    )
}

#[tokio::test]
async fn the_hold_route_sets_and_clears_audits_changes_only_and_shows_in_list_and_item() {
    let (a, _g) = admin(0).await;
    let c = conv(&a.pool, "c1", "r", 1).await;
    let path = format!("/admin/conversations/{c}/hold");

    assert_eq!(
        a.get(&format!("/admin/conversations/{c}")).await.1["retention_hold"],
        false
    );
    let (st, body) = a.put(&path, json!({"hold": true})).await;
    assert_eq!(
        (st, body["retention_hold"].as_bool(), body["id"].as_str()),
        (200, Some(true), Some(c.to_string().as_str()))
    );
    let (st, _) = a.put(&path, json!({"hold": true})).await;
    assert_eq!(st, 200, "idempotent");
    let rows = audit(&a.pool, &format!("conversation:{c}")).await;
    assert_eq!(rows.len(), 1, "a no-op writes no audit row: {rows:?}");
    assert_eq!(
        (rows[0].1.as_str(), rows[0].2.as_str(), rows[0].3.as_deref()),
        ("admin", "retention_hold false -> true", Some("admin"))
    );
    assert!(rows[0].0.is_some(), "the acting admin is the principal");

    assert_eq!(
        a.get(&format!("/admin/conversations/{c}")).await.1["retention_hold"],
        true
    );
    assert_eq!(
        a.get("/admin/conversations").await.1["items"][0]["retention_hold"],
        true
    );

    a.put(&path, json!({"hold": false})).await;
    assert_eq!(audit(&a.pool, &format!("conversation:{c}")).await.len(), 2);
    assert_eq!(
        a.get(&format!("/admin/conversations/{c}")).await.1["retention_hold"],
        false
    );
}

#[tokio::test]
async fn the_hold_route_refuses_bad_ids_bodies_unknown_conversations_and_missing_grants() {
    let (a, _g) = admin(0).await;
    let c = conv(&a.pool, "c1", "r", 1).await;
    let path = format!("/admin/conversations/{c}/hold");
    let (st, body) = a
        .put(
            &format!("/admin/conversations/{}/hold", Uuid::new_v4()),
            json!({"hold": true}),
        )
        .await;
    assert_eq!((st, body["code"].as_str()), (404, Some("not_found")));
    let (st, body) = a
        .put("/admin/conversations/nope/hold", json!({"hold": true}))
        .await;
    assert_eq!((st, body["code"].as_str()), (400, Some("invalid_id")));
    for bad in [
        json!({}),
        json!({"hold": "yes"}),
        json!({"hold": true, "extra": 1}),
        json!([]),
    ] {
        let (st, _) = a.put(&path, bad.clone()).await;
        assert!((400..500).contains(&st) && st != 404, "{bad}: {st}");
    }
    assert_eq!(audit(&a.pool, &format!("conversation:{c}")).await.len(), 0);

    // Read alone is not enough to change the flag; nothing at all is a 403 everywhere.
    let reader = user_token(
        &a.pool,
        a.addr,
        "reader",
        &[("read", "admin:conversations")],
    )
    .await;
    let nobody = user_token(&a.pool, a.addr, "nobody", &[]).await;
    let (st, _) = send_as(
        &a.client,
        a.addr,
        &reader,
        reqwest::Method::PUT,
        &path,
        Some(json!({"hold": true})),
    )
    .await;
    assert_eq!(st, 403);
    let (st, _) = send_as(
        &a.client,
        a.addr,
        &nobody,
        reqwest::Method::PUT,
        &path,
        Some(json!({"hold": true})),
    )
    .await;
    assert_eq!(st, 403);
    let (st, _) = send_as(
        &a.client,
        a.addr,
        &nobody,
        reqwest::Method::GET,
        "/admin/retention/conversations/preview",
        None,
    )
    .await;
    assert_eq!(st, 403);
    let (st, _) = send_as(
        &a.client,
        a.addr,
        &reader,
        reqwest::Method::GET,
        "/admin/retention/conversations/preview",
        None,
    )
    .await;
    assert_eq!(
        st, 200,
        "read admin:conversations is enough for the preview"
    );
    assert_eq!(audit(&a.pool, &format!("conversation:{c}")).await.len(), 0);
}

#[tokio::test]
async fn the_preview_counts_what_the_pass_would_consider_and_matches_the_pass() {
    let _l = PASS_LOCK.lock().await;
    let (a, _g) = admin(30).await;
    more_instance(&a.pool, "keep", Some(0)).await;
    more_instance(&a.pool, "short", Some(10)).await;
    let old = conv(&a.pool, "c1", "old", 90).await;
    let mid = conv(&a.pool, "c1", "mid", 40).await;
    let held = conv(&a.pool, "c1", "held", 60).await;
    conv(&a.pool, "c1", "fresh", 5).await;
    conv(&a.pool, "keep", "r", 500).await;
    conv(&a.pool, "short", "r", 20).await;
    let admin_id = common::insert_user(&a.pool, "holder").await;
    set_hold(&a.pool, held, true, admin_id).await.unwrap();

    // The effective policy: c1 (default 30): old, mid, held; short (10): one; keep: none.
    let (st, p) = a.get("/admin/retention/conversations/preview").await;
    assert_eq!(st, 200, "{p}");
    assert_eq!(
        (
            p["total"].as_i64(),
            p["held"].as_i64(),
            p["would_delete"].as_i64()
        ),
        (Some(4), Some(1), Some(3)),
        "{p}"
    );
    assert_eq!(
        (
            p["days"].is_null(),
            p["channel_instance"].is_null(),
            p["upper_bound"].as_bool()
        ),
        (true, true, Some(true))
    );
    assert!(p["oldest_last_activity"].is_string() && p["newest_last_activity"].is_string());
    let ts = |k: &str| chrono::DateTime::parse_from_rfc3339(p[k].as_str().unwrap()).unwrap();
    assert!(ts("oldest_last_activity") < ts("newest_last_activity"));

    // `channel_instance` narrows; `days` is a uniform hypothetical that ignores overrides (keep included).
    let (_, p) = a
        .get("/admin/retention/conversations/preview?channel_instance=c1")
        .await;
    assert_eq!(
        (
            p["total"].as_i64(),
            p["held"].as_i64(),
            p["would_delete"].as_i64(),
            p["channel_instance"].as_str()
        ),
        (Some(3), Some(1), Some(2), Some("c1"))
    );
    let (_, p) = a
        .get("/admin/retention/conversations/preview?days=50")
        .await;
    assert_eq!(
        (p["total"].as_i64(), p["held"].as_i64(), p["days"].as_i64()),
        (Some(3), Some(1), Some(50)),
        "old, held, keep(500): {p}"
    );
    let (_, p) = a
        .get("/admin/retention/conversations/preview?days=50&channel_instance=c1")
        .await;
    assert_eq!(
        (p["total"].as_i64(), p["would_delete"].as_i64()),
        (Some(2), Some(1))
    );
    let (_, p) = a
        .get("/admin/retention/conversations/preview?days=3650")
        .await;
    assert_eq!(
        (
            p["total"].as_i64(),
            p["oldest_last_activity"].is_null(),
            p["newest_last_activity"].is_null()
        ),
        (Some(0), true, true)
    );

    // The same state through the pass: it erases exactly `would_delete` of the effective-policy preview (nothing busy here).
    let w_deps = test_deps(a.pool.clone());
    let r = run_conversation_pass(
        &Arc::new(w_deps),
        30,
        ConversationOptions::PRODUCTION,
        &|| false,
    )
    .await;
    assert_eq!(r.erased, 3, "{r:?}");
    assert!(
        !exists(&a.pool, old).await && !exists(&a.pool, mid).await && exists(&a.pool, held).await
    );
    let (_, p) = a.get("/admin/retention/conversations/preview").await;
    assert_eq!(
        (
            p["total"].as_i64(),
            p["held"].as_i64(),
            p["would_delete"].as_i64()
        ),
        (Some(1), Some(1), Some(0)),
        "only the held one is left: {p}"
    );
    assert!(p["oldest_last_activity"].is_null());
}

#[tokio::test]
async fn the_preview_refuses_bad_queries_and_unknown_instances() {
    let (a, _g) = admin(0).await;
    for (q, code) in [
        ("days=0", "invalid_days"),
        ("days=3651", "invalid_days"),
        ("days=abc", "invalid_days"),
        ("days=-1", "invalid_days"),
        ("days=", "invalid_days"),
        ("bogus=1", "unknown_parameter"),
    ] {
        let (st, body) = a
            .get(&format!("/admin/retention/conversations/preview?{q}"))
            .await;
        assert_eq!(
            (st, body["code"].as_str()),
            (400, Some(code)),
            "{q}: {body}"
        );
    }
    let (st, body) = a
        .get("/admin/retention/conversations/preview?channel_instance=nope")
        .await;
    assert_eq!((st, body["code"].as_str()), (404, Some("not_found")));
    let (st, p) = a.get("/admin/retention/conversations/preview").await;
    assert_eq!(
        (st, p["total"].as_i64()),
        (200, Some(0)),
        "default 0 and no overrides: nothing counts"
    );
}

// ---------------------------------------------------------------- channel instance field

fn body(extra: Value) -> Value {
    let mut b = json!({"id": "web", "type": "test-channel"});
    for (k, v) in extra.as_object().unwrap() {
        b[k] = v.clone();
    }
    b
}

#[tokio::test]
async fn the_instance_field_round_trips_audits_changes_and_a_put_without_it_clears_it_with_a_warning(
) {
    let (a, _g) = admin(0).await;
    let (st, created) = a
        .put(
            "/admin/channel-instances/web",
            body(json!({"conversation_retention_days": 14})),
        )
        .await;
    assert_eq!(st, 201, "{created}");
    assert_eq!(created["conversation_retention_days"], 14);
    let (_, got) = a.get("/admin/channel-instances/web").await;
    assert_eq!(got["conversation_retention_days"], 14);
    assert_eq!(
        a.get("/admin/channel-instances").await.1["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["id"] == "web")
            .unwrap()["conversation_retention_days"],
        14
    );
    let rows = audit(&a.pool, "channel_instance:web:conversation_retention").await;
    assert_eq!(
        rows.len(),
        1,
        "a create with a value writes one row: {rows:?}"
    );
    assert_eq!(
        (rows[0].1.as_str(), rows[0].2.as_str(), rows[0].3.as_deref()),
        (
            "admin",
            "conversation_retention_days: default -> 14",
            Some("admin")
        )
    );

    // The same value again: no new row.
    let (st, _) = a
        .put(
            "/admin/channel-instances/web",
            body(json!({"conversation_retention_days": 14})),
        )
        .await;
    assert_eq!(st, 200);
    assert_eq!(
        audit(&a.pool, "channel_instance:web:conversation_retention")
            .await
            .len(),
        1
    );

    // 0 = keep is a real value, distinct from absent.
    let (st, r) = a
        .put(
            "/admin/channel-instances/web",
            body(json!({"conversation_retention_days": 0})),
        )
        .await;
    assert_eq!(
        (st, &r["conversation_retention_days"]),
        (200, &json!(0)),
        "{r}"
    );
    assert_eq!(
        a.get("/admin/channel-instances/web").await.1["conversation_retention_days"],
        0
    );
    let rows = audit(&a.pool, "channel_instance:web:conversation_retention").await;
    assert_eq!(
        rows.last().unwrap().2,
        "conversation_retention_days: 14 -> 0"
    );
    assert!(r["warnings"].as_array().is_none_or(|w| !w
        .iter()
        .any(|x| x.as_str().unwrap().contains("conversation_retention_days"))));

    // A PUT is a full replace: omitting the field (or sending null) clears it, with a warning and an audit row.
    for omit in [
        body(json!({})),
        body(json!({"conversation_retention_days": null})),
    ] {
        a.put(
            "/admin/channel-instances/web",
            body(json!({"conversation_retention_days": 7})),
        )
        .await;
        let (st, r) = a.put("/admin/channel-instances/web", omit).await;
        assert_eq!(st, 200, "{r}");
        assert!(
            r.get("conversation_retention_days").is_none(),
            "NULL is omitted from the object: {r}"
        );
        assert!(
            r["warnings"].as_array().unwrap().iter().any(|x| x
                .as_str()
                .unwrap()
                .starts_with("conversation_retention_days was omitted")),
            "{r}"
        );
        assert_eq!(
            audit(&a.pool, "channel_instance:web:conversation_retention")
                .await
                .last()
                .unwrap()
                .2,
            "conversation_retention_days: 7 -> default"
        );
    }
    // Omitting it when nothing was stored: no warning, no row.
    let n = audit(&a.pool, "channel_instance:web:conversation_retention")
        .await
        .len();
    let (_, r) = a.put("/admin/channel-instances/web", body(json!({}))).await;
    assert!(
        r["warnings"].as_array().is_none_or(|w| !w
            .iter()
            .any(|x| x.as_str().unwrap().contains("conversation_retention_days"))),
        "{r}"
    );
    assert_eq!(
        audit(&a.pool, "channel_instance:web:conversation_retention")
            .await
            .len(),
        n
    );
}

#[tokio::test]
async fn the_instance_field_is_validated() {
    let (a, _g) = admin(0).await;
    a.put(
        "/admin/channel-instances/web",
        body(json!({"conversation_retention_days": 5})),
    )
    .await;
    for bad in [
        json!(-1),
        json!(3651),
        json!("30"),
        json!(1.5),
        json!(true),
        json!([1]),
    ] {
        let (st, r) = a
            .put(
                "/admin/channel-instances/web",
                body(json!({"conversation_retention_days": bad.clone()})),
            )
            .await;
        assert_eq!(st, 400, "{bad}: {r}");
    }
    let (_, got) = a.get("/admin/channel-instances/web").await;
    assert_eq!(
        got["conversation_retention_days"], 5,
        "a refused PUT changed nothing"
    );
    for ok in [0, 1, 3650] {
        let (st, _) = a
            .put(
                "/admin/channel-instances/web",
                body(json!({"conversation_retention_days": ok})),
            )
            .await;
        assert_eq!(st, 200, "{ok}");
    }
}
