//! Migration 0096 and the store layer of the external agent-run API (docs/specs/2026-12-02-v2-agent-run-api.md sections 6, 7, 14).

use kubeclaw_store::agent_run::{self, ApiRunState, NewRun, RunStatus, StartedBy};
use kubeclaw_store::conversation::{self, ApiConversation, EraseBy};
use kubeclaw_store::registry::{self, API_CHANNEL_INSTANCE, API_CHANNEL_TYPE};
use kubeclaw_store::task::{self, Headroom};
use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
use serde_json::json;
use sqlx::PgPool;
use std::time::Duration;
use uuid::Uuid;

const OWNER: Uuid = Uuid::from_u128(0x6b63_6c65_6173_6500_0000_0000_0000_0002);
const LEASE: Duration = Duration::from_secs(60);

struct World {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    alice: Uuid,
    bob: Uuid,
}

async fn world() -> World {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    registry::ensure_api_channel(&pool).await.unwrap();
    insert_channel(&pool, "chat", "none").await;
    let alice = insert_user(&pool, "alice", None, "active").await;
    let bob = insert_user(&pool, "bob", None, "active").await;
    World {
        pool,
        _g: g,
        alice,
        bob,
    }
}

async fn conversation_on(w: &World, instance: &str, owner: Uuid) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO conversation (channel_instance_id, conversation_ref, owner_principal) VALUES ($1, $2, $3) RETURNING id",
    )
    .bind(instance)
    .bind(Uuid::new_v4().to_string())
    .bind(owner)
    .fetch_one(&w.pool)
    .await
    .unwrap()
}

async fn agent_task(w: &World, id: Uuid, principal: Uuid, conv: Uuid, instance: &str) {
    sqlx::query(
        "INSERT INTO task (id, source, capability, external_id, external_key, principal, channel_instance_id, \
            conversation_ref, conversation_id, origin_turn_id, description, status, deadline_at) \
         VALUES ($1, 'agent', 'general', $2, $2, $3, $4, 'ref', $5, 't1', 'subagent', 'running', now() + interval '1 hour')",
    )
    .bind(id)
    .bind(format!("agent:{id}"))
    .bind(principal)
    .bind(instance)
    .bind(conv)
    .execute(&w.pool)
    .await
    .unwrap();
}

/// A background run for `principal` on `instance` (its own conversation and task); returns the run id.
async fn run_on(w: &World, instance: &str, principal: Uuid, profile: &str, by: StartedBy) -> Uuid {
    let conv = conversation_on(w, instance, principal).await;
    let id = Uuid::new_v4();
    agent_task(w, id, principal, conv, instance).await;
    agent_run::insert(
        &w.pool,
        &NewRun {
            id: Some(id),
            profile: profile.into(),
            mode: "background".into(),
            principal,
            conversation_id: conv,
            channel_instance_id: instance.into(),
            conversation_ref: "ref".into(),
            parent_turn_id: "t1".into(),
            parent_tool_use_id: "tu1".into(),
            task_id: Some(id),
            status: RunStatus::Pending,
            profile_snapshot: json!({"name": profile}),
            effective_tools: json!([]),
            model: None,
            task_text: "do it".into(),
            chain_depth: 0,
            attachments: vec![],
            started_by: by,
            started_via: None,
            approval_reachable: false,
            run_depth: 0,
            parent_run_id: None,
            api_key: None,
        },
        OWNER,
        LEASE,
        None,
    )
    .await
    .unwrap();
    id
}

async fn api_run(w: &World, principal: Uuid, profile: &str) -> Uuid {
    run_on(w, API_CHANNEL_INSTANCE, principal, profile, StartedBy::Api).await
}

#[tokio::test]
async fn migration_0096_accepts_api_and_refuses_unknown() {
    let w = world().await;
    let id = api_run(&w, w.alice, "general").await;
    let by: String = sqlx::query_scalar("SELECT started_by FROM agent_run WHERE id = $1")
        .bind(id)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(by, "api");
    // existing values still valid
    run_on(&w, "chat", w.alice, "general", StartedBy::Model).await;
    let conv = conversation_on(&w, "chat", w.alice).await;
    let bogus = sqlx::query(
        "INSERT INTO agent_run (profile, mode, principal, conversation_id, channel_instance_id, conversation_ref, parent_turn_id, \
            parent_tool_use_id, status, profile_snapshot, effective_tools, task_text, started_by) \
         VALUES ('g', 'foreground', $1, $2, 'chat', 'r', 't', 'u', 'running', '{}', '[]', 'x', 'bogus')",
    )
    .bind(w.alice)
    .bind(conv)
    .execute(&w.pool)
    .await;
    assert!(bogus.is_err());
    let validated: bool = sqlx::query_scalar(
        "SELECT convalidated FROM pg_constraint WHERE conname = 'agent_run_started_by_check'",
    )
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert!(validated);
}

#[tokio::test]
async fn api_run_state_free_existing_burned() {
    let w = world().await;
    let fresh = Uuid::new_v4();
    assert!(matches!(
        agent_run::api_run_state(&w.pool, fresh, w.alice)
            .await
            .unwrap(),
        ApiRunState::Free
    ));

    let id = api_run(&w, w.alice, "general").await;
    match agent_run::api_run_state(&w.pool, id, w.alice)
        .await
        .unwrap()
    {
        ApiRunState::Existing(row) => assert_eq!((row.id, row.started_by.as_str()), (id, "api")),
        other => panic!("expected Existing, got {other:?}"),
    }
    // another principal: not Existing (the id is taken by its task key)
    assert!(matches!(
        agent_run::api_run_state(&w.pool, id, w.bob).await.unwrap(),
        ApiRunState::Burned
    ));

    // a chat run's id is never Existing through the API
    let chat = run_on(&w, "chat", w.alice, "general", StartedBy::Model).await;
    assert!(matches!(
        agent_run::api_run_state(&w.pool, chat, w.alice)
            .await
            .unwrap(),
        ApiRunState::Burned
    ));

    // erased conversation: the run row cascades away, the task key stays
    sqlx::query(
        "DELETE FROM conversation WHERE id = (SELECT conversation_id FROM agent_run WHERE id = $1)",
    )
    .bind(id)
    .execute(&w.pool)
    .await
    .unwrap();
    assert!(agent_run::get(&w.pool, id).await.unwrap().is_none());
    assert!(matches!(
        agent_run::api_run_state(&w.pool, id, w.alice)
            .await
            .unwrap(),
        ApiRunState::Burned
    ));
}

#[tokio::test]
async fn get_api_run_scopes_and_carries_the_deadline() {
    let w = world().await;
    let id = api_run(&w, w.alice, "general").await;
    let got = agent_run::get_api_run(&w.pool, id, w.alice)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got.row.id, id);
    let want: chrono::DateTime<chrono::Utc> =
        sqlx::query_scalar("SELECT deadline_at FROM task WHERE id = $1")
            .bind(id)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(got.deadline_at, Some(want));
    assert!(agent_run::get_api_run(&w.pool, id, w.bob)
        .await
        .unwrap()
        .is_none());
    let chat = run_on(&w, "chat", w.alice, "general", StartedBy::Model).await;
    assert!(agent_run::get_api_run(&w.pool, chat, w.alice)
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn list_api_runs_scopes_filters_and_pages() {
    let w = world().await;
    let mut mine = vec![];
    for i in 0..5 {
        mine.push(api_run(&w, w.alice, if i % 2 == 0 { "general" } else { "other" }).await);
    }
    api_run(&w, w.bob, "general").await;
    run_on(&w, "chat", w.alice, "general", StartedBy::Model).await;
    sqlx::query("UPDATE agent_run SET status = 'cancelled', ended_at = now() WHERE id = $1")
        .bind(mine[0])
        .execute(&w.pool)
        .await
        .unwrap();

    let all = agent_run::list_api_runs(&w.pool, w.alice, None, None, None, 50)
        .await
        .unwrap();
    assert_eq!(all.len(), 5);
    assert!(all
        .iter()
        .all(|r| r.principal == w.alice && r.channel_instance_id == API_CHANNEL_INSTANCE));
    assert!(
        all.windows(2)
            .all(|p| (p[0].created_at, p[0].id) >= (p[1].created_at, p[1].id)),
        "newest first"
    );

    let general = agent_run::list_api_runs(&w.pool, w.alice, None, Some("general"), None, 50)
        .await
        .unwrap();
    assert_eq!(general.len(), 3);
    let cancelled =
        agent_run::list_api_runs(&w.pool, w.alice, Some(RunStatus::Cancelled), None, None, 50)
            .await
            .unwrap();
    assert_eq!(
        cancelled.iter().map(|r| r.id).collect::<Vec<_>>(),
        vec![mine[0]]
    );

    // keyset: pages of 2 walk every row once
    let mut seen = vec![];
    let mut after = None;
    loop {
        let page = agent_run::list_api_runs(&w.pool, w.alice, None, None, after, 2)
            .await
            .unwrap();
        if page.is_empty() {
            break;
        }
        after = page.last().map(|r| (r.created_at, r.id));
        seen.extend(page.iter().map(|r| r.id));
    }
    let mut want: Vec<Uuid> = all.iter().map(|r| r.id).collect();
    assert_eq!(seen, want);
    want.sort();
    seen.sort();
    assert_eq!(seen, want);
}

#[tokio::test]
async fn count_active_api_runs_counts_only_unfinished_api_runs() {
    let w = world().await;
    let a = api_run(&w, w.alice, "general").await;
    let b = api_run(&w, w.alice, "general").await;
    let c = api_run(&w, w.alice, "general").await;
    let d = api_run(&w, w.alice, "general").await;
    api_run(&w, w.bob, "general").await;
    run_on(&w, "chat", w.alice, "general", StartedBy::Model).await;
    assert_eq!(
        agent_run::count_active_api_runs(&w.pool, w.alice)
            .await
            .unwrap(),
        4
    );
    sqlx::query("UPDATE agent_run SET status = 'running', started_at = now(), owner_instance = $2, lease_until = now() + interval '1 min' WHERE id = $1")
        .bind(a).bind(OWNER).execute(&w.pool).await.unwrap();
    sqlx::query("UPDATE agent_run SET status = 'waiting' WHERE id = $1")
        .bind(b)
        .execute(&w.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE agent_run SET status = 'completed', ended_at = now() WHERE id = $1")
        .bind(c)
        .execute(&w.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE agent_run SET status = 'failed', ended_at = now() WHERE id = $1")
        .bind(d)
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(
        agent_run::count_active_api_runs(&w.pool, w.alice)
            .await
            .unwrap(),
        2
    );
}

#[tokio::test]
async fn agent_headroom_reports_the_caps_without_writing() {
    let w = world().await;
    assert_eq!(
        task::agent_headroom(&w.pool, w.alice, 100, task::MAX_RUNNING_TASKS_PER_PRINCIPAL)
            .await
            .unwrap(),
        Headroom::Ok
    );
    // bob holds 3 running agent tasks: the global cap of 3 is reached for alice, the principal cap is not
    for _ in 0..3 {
        let conv = conversation_on(&w, "chat", w.bob).await;
        agent_task(&w, Uuid::new_v4(), w.bob, conv, "chat").await;
    }
    assert_eq!(
        task::agent_headroom(&w.pool, w.alice, 3, task::MAX_RUNNING_TASKS_PER_PRINCIPAL)
            .await
            .unwrap(),
        Headroom::GlobalCap
    );
    assert_eq!(
        task::agent_headroom(&w.pool, w.alice, 4, task::MAX_RUNNING_TASKS_PER_PRINCIPAL)
            .await
            .unwrap(),
        Headroom::Ok
    );
    // 20 running tasks of any source for one principal
    let conv = conversation_on(&w, "chat", w.alice).await;
    for _ in 0..task::MAX_RUNNING_TASKS_PER_PRINCIPAL {
        agent_task(&w, Uuid::new_v4(), w.alice, conv, "chat").await;
    }
    assert_eq!(
        task::agent_headroom(
            &w.pool,
            w.alice,
            1000,
            task::MAX_RUNNING_TASKS_PER_PRINCIPAL
        )
        .await
        .unwrap(),
        Headroom::PrincipalCap
    );
    assert_eq!(
        task::agent_headroom(&w.pool, w.alice, 1, task::MAX_RUNNING_TASKS_PER_PRINCIPAL)
            .await
            .unwrap(),
        Headroom::PrincipalCap,
        "principal cap is checked first"
    );
    let tasks: i64 = sqlx::query_scalar("SELECT count(*) FROM task")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(tasks, 23);
}

#[tokio::test]
async fn api_result_text_is_text_blocks_only_and_bounded() {
    let w = world().await;
    let conv = conversation_on(&w, API_CHANNEL_INSTANCE, w.alice).await;
    let id = Uuid::new_v4();
    agent_task(&w, id, w.alice, conv, API_CHANNEL_INSTANCE).await;
    assert_eq!(
        task::api_result_text(&w.pool, id).await.unwrap(),
        None,
        "no result yet"
    );
    assert_eq!(
        task::api_result_text(&w.pool, Uuid::new_v4())
            .await
            .unwrap(),
        None,
        "no such task"
    );

    let big = "x".repeat(20_000);
    let content = json!([
        {"type": "text", "text": "first"},
        {"type": "resource_link", "uri": "kubeclaw://file/1", "name": "secret-file"},
        {"type": "image", "data": "AAAA", "mimeType": "image/png"},
        {"type": "text", "text": "second"},
    ]);
    sqlx::query("UPDATE task SET status = 'completed', delivery_status = 'undeliverable', result_preview = 'p', result_is_error = false, ended_at = now(), result_content = $2 WHERE id = $1")
        .bind(id).bind(&content).execute(&w.pool).await.unwrap();
    assert_eq!(
        task::api_result_text(&w.pool, id).await.unwrap().as_deref(),
        Some("first\nsecond")
    );

    sqlx::query("UPDATE task SET result_content = $2 WHERE id = $1")
        .bind(id)
        .bind(json!([{"type": "text", "text": big}, {"type": "text", "text": "tail"}]))
        .execute(&w.pool)
        .await
        .unwrap();
    let cut = task::api_result_text(&w.pool, id).await.unwrap().unwrap();
    assert!(
        cut.ends_with('x') && !cut.contains("tail"),
        "the first block alone fills the cut"
    );
    assert_eq!(cut.chars().count(), task::API_RESULT_TEXT_CHARS as usize);
    assert_eq!(
        task::API_RESULT_TEXT_CHARS,
        16_400,
        "16000 characters of report plus the framing header line"
    );

    sqlx::query("UPDATE task SET result_content = $2 WHERE id = $1")
        .bind(id)
        .bind(json!([{"type": "image", "data": "AAAA"}]))
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(
        task::api_result_text(&w.pool, id).await.unwrap(),
        None,
        "no text block"
    );
}

#[tokio::test]
async fn create_api_conversation_created_existing_inactive() {
    let w = world().await;
    let id = match conversation::create_api_conversation(
        &w.pool,
        API_CHANNEL_INSTANCE,
        "ref-1",
        w.alice,
    )
    .await
    .unwrap()
    {
        ApiConversation::Created(id) => id,
        other => panic!("expected Created, got {other:?}"),
    };
    let (owner, kind): (Option<Uuid>, Option<i16>) =
        sqlx::query_as("SELECT owner_principal, kind FROM conversation WHERE id = $1")
            .bind(id)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!((owner, kind), (Some(w.alice), Some(1)));
    assert_eq!(
        conversation::create_api_conversation(&w.pool, API_CHANNEL_INSTANCE, "ref-1", w.alice)
            .await
            .unwrap(),
        ApiConversation::Existing(id)
    );
    let n: i64 =
        sqlx::query_scalar("SELECT count(*) FROM conversation WHERE conversation_ref = 'ref-1'")
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(n, 1);

    let carol = insert_user(&w.pool, "carol", None, "disabled").await;
    assert_eq!(
        conversation::create_api_conversation(&w.pool, API_CHANNEL_INSTANCE, "ref-2", carol)
            .await
            .unwrap(),
        ApiConversation::PrincipalInactive
    );
    let n: i64 =
        sqlx::query_scalar("SELECT count(*) FROM conversation WHERE conversation_ref = 'ref-2'")
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(n, 0);
}

#[tokio::test]
async fn delete_orphan_only_removes_a_conversation_without_runs() {
    let w = world().await;
    let ApiConversation::Created(orphan) =
        conversation::create_api_conversation(&w.pool, API_CHANNEL_INSTANCE, "orphan", w.alice)
            .await
            .unwrap()
    else {
        panic!()
    };
    let run = api_run(&w, w.alice, "general").await;
    let held: Uuid = sqlx::query_scalar("SELECT conversation_id FROM agent_run WHERE id = $1")
        .bind(run)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert!(!conversation::delete_orphan(&w.pool, held).await.unwrap());
    assert!(conversation::delete_orphan(&w.pool, orphan).await.unwrap());
    assert!(!conversation::delete_orphan(&w.pool, orphan).await.unwrap());
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM conversation WHERE id = ANY($1)")
        .bind(vec![orphan, held])
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(left, 1);
    let audit: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource = $1")
        .bind(format!("conversation:{orphan}"))
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(audit, 0, "no audit row");
}

#[tokio::test]
async fn erase_by_api_writes_the_user_audit_row() {
    let w = world().await;
    let ApiConversation::Created(conv) =
        conversation::create_api_conversation(&w.pool, API_CHANNEL_INSTANCE, "to-erase", w.alice)
            .await
            .unwrap()
    else {
        panic!()
    };
    let counts = conversation::erase_by_id_as(&w.pool, conv, EraseBy::Api(w.alice))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(counts.conversation_id, conv);
    let (principal, via, reason): (Option<Uuid>, Option<String>, String) =
        sqlx::query_as("SELECT principal, via, reason FROM authz_audit WHERE resource = $1")
            .bind(format!("conversation:{conv}"))
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!((principal, via.as_deref()), (Some(w.alice), Some("api")));
    assert!(reason.contains("erased by api"), "{reason}");
    assert!(
        conversation::erase_by_id_as(&w.pool, conv, EraseBy::Api(w.alice))
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn ensure_api_channel_creates_once_and_preserves_edits() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let first = registry::ensure_api_channel(&pool).await.unwrap();
    assert!(first.manifest_created && first.instance_created);
    let (cm, ver, img, feat): (String, String, Option<String>, Option<serde_json::Value>) =
        sqlx::query_as("SELECT credential_mode, verification, image, features FROM channel_manifest WHERE type = $1")
            .bind(API_CHANNEL_TYPE).fetch_one(&pool).await.unwrap();
    assert_eq!(
        (cm.as_str(), ver.as_str(), img, feat),
        ("local", "none", None, None)
    );
    let (ty, cfg, cred, gp): (String, serde_json::Value, Option<String>, String) = sqlx::query_as(
        "SELECT type, config, credential_ref, group_policy FROM channel_instance WHERE id = $1",
    )
    .bind(API_CHANNEL_INSTANCE)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        (ty.as_str(), cfg, gp.as_str()),
        ("api", json!({}), "dm_only")
    );
    assert_eq!(
        cred.as_deref().map(str::len),
        Some(64),
        "a sha256 hex digest"
    );

    sqlx::query("UPDATE channel_instance SET conversation_retention_days = 7 WHERE id = $1")
        .bind(API_CHANNEL_INSTANCE)
        .execute(&pool)
        .await
        .unwrap();
    let second = registry::ensure_api_channel(&pool).await.unwrap();
    assert!(!second.manifest_created && !second.instance_created);
    let (days, cred2): (Option<i32>, Option<String>) = sqlx::query_as(
        "SELECT conversation_retention_days, credential_ref FROM channel_instance WHERE id = $1",
    )
    .bind(API_CHANNEL_INSTANCE)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((days, cred2), (Some(7), cred));
}

#[tokio::test]
async fn ensure_api_channel_errors_on_a_kubeclaw_api_of_another_type() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "other", "none").await;
    sqlx::query("UPDATE channel_instance SET id = $1 WHERE id = 'other'")
        .bind(API_CHANNEL_INSTANCE)
        .execute(&pool)
        .await
        .unwrap();
    let err = registry::ensure_api_channel(&pool)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains(API_CHANNEL_INSTANCE) && err.contains("other-type"),
        "{err}"
    );
    let manifest: i64 =
        sqlx::query_scalar("SELECT count(*) FROM channel_manifest WHERE type = 'api'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(manifest, 0, "the failed ensure rolled back");
}

#[tokio::test]
async fn ensure_api_channel_leaves_operator_rows_alone() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    sqlx::query(
        "INSERT INTO channel_manifest (type, credential_mode, verification, allowed_entries, verification_config) \
         VALUES ('api', 'brokered', 'signed_webhook', '{}', '{}'::jsonb)",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO channel_instance (id, type, config, credential_ref) VALUES ('mine', 'api', '{}'::jsonb, NULL)")
        .execute(&pool)
        .await
        .unwrap();
    let out = registry::ensure_api_channel(&pool).await.unwrap();
    assert!(!out.manifest_created && out.instance_created);
    let (cm, ver): (String, String) = sqlx::query_as(
        "SELECT credential_mode, verification FROM channel_manifest WHERE type = 'api'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        (cm.as_str(), ver.as_str()),
        ("brokered", "signed_webhook"),
        "never overwritten"
    );
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM channel_instance WHERE type = 'api'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n, 2);
}

#[tokio::test]
async fn the_api_start_lock_is_per_principal_bounded_and_released_by_unlock_or_drop() {
    let w = world().await;
    let wait = Duration::from_millis(150);
    let gate = agent_run::ApiStartGate::new(4);
    let held = agent_run::lock_api_start(&w.pool, &gate, w.alice, wait)
        .await
        .unwrap()
        .expect("free");
    // The same principal waits out `wait` and gets nothing; another principal is not blocked.
    let began = std::time::Instant::now();
    assert!(agent_run::lock_api_start(&w.pool, &gate, w.alice, wait)
        .await
        .unwrap()
        .is_err());
    assert!(began.elapsed() >= wait);
    let bobs = agent_run::lock_api_start(&w.pool, &gate, w.bob, wait)
        .await
        .unwrap()
        .expect("another principal's lock is separate");
    bobs.unlock().await;
    // `unlock` frees it, and the connection went back to the pool unlocked.
    held.unlock().await;
    let again = agent_run::lock_api_start(&w.pool, &gate, w.alice, wait)
        .await
        .unwrap()
        .expect("freed by unlock");
    // Dropped without unlock: the connection is closed, which releases the lock (it never returns to the pool holding it).
    drop(again);
    let after_drop = agent_run::lock_api_start(&w.pool, &gate, w.alice, Duration::from_secs(5))
        .await
        .unwrap()
        .expect("freed by drop");
    after_drop.unlock().await;
    // A waiter acquires the lock as soon as the holder lets go.
    let held = agent_run::lock_api_start(&w.pool, &gate, w.alice, wait)
        .await
        .unwrap()
        .unwrap();
    let pool = w.pool.clone();
    let gate2 = gate.clone();
    let alice = w.alice;
    let waiter = tokio::spawn(async move {
        agent_run::lock_api_start(&pool, &gate2, alice, Duration::from_secs(10))
            .await
            .unwrap()
            .is_ok()
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!waiter.is_finished());
    held.unlock().await;
    assert!(tokio::time::timeout(Duration::from_secs(10), waiter)
        .await
        .unwrap()
        .unwrap());
}

#[tokio::test]
async fn delete_orphan_leaves_a_conversation_a_running_task_is_anchored_to() {
    let w = world().await;
    // A start in flight: the winner's task exists, its run row does not yet. A loser's cleanup must not remove the conversation.
    let ApiConversation::Created(conv) =
        conversation::create_api_conversation(&w.pool, API_CHANNEL_INSTANCE, "run:x", w.alice)
            .await
            .unwrap()
    else {
        panic!()
    };
    let id = Uuid::new_v4();
    agent_task(&w, id, w.alice, conv, API_CHANNEL_INSTANCE).await;
    assert!(!conversation::delete_orphan(&w.pool, conv).await.unwrap());
    // Once the task has ended and there is no run, the conversation is an orphan.
    task::cancel_task_system(&w.pool, task::TaskId(id), "test")
        .await
        .unwrap();
    assert!(conversation::delete_orphan(&w.pool, conv).await.unwrap());
}

#[tokio::test]
async fn a_fresh_api_run_view_matches_the_row_read_back() {
    let w = world().await;
    let ApiConversation::Created(conv) =
        conversation::create_api_conversation(&w.pool, API_CHANNEL_INSTANCE, "run:f", w.alice)
            .await
            .unwrap()
    else {
        panic!()
    };
    let id = Uuid::new_v4();
    agent_task(&w, id, w.alice, conv, API_CHANNEL_INSTANCE).await;
    let new = NewRun {
        id: Some(id),
        profile: "general".into(),
        mode: "background".into(),
        principal: w.alice,
        conversation_id: conv,
        channel_instance_id: API_CHANNEL_INSTANCE.into(),
        conversation_ref: "run:f".into(),
        parent_turn_id: format!("api:{id}"),
        parent_tool_use_id: String::new(),
        task_id: Some(id),
        status: RunStatus::Pending,
        profile_snapshot: json!({"name": "general"}),
        effective_tools: json!(["plain"]),
        model: Some("m".into()),
        task_text: "do it".into(),
        chain_depth: 0,
        attachments: vec![],
        started_by: StartedBy::Api,
        started_via: None,
        approval_reachable: true,
        run_depth: 0,
        parent_run_id: None,
        api_key: None,
    };
    agent_run::insert(&w.pool, &new, OWNER, LEASE, None)
        .await
        .unwrap();
    let read = agent_run::get_api_run(&w.pool, id, w.alice)
        .await
        .unwrap()
        .unwrap();
    let fresh = agent_run::ApiRun::fresh(&new, id, read.row.created_at, read.deadline_at.unwrap());
    let (a, b) = (&fresh.row, &read.row);
    assert_eq!(
        (
            &a.id,
            &a.profile,
            &a.mode,
            &a.principal,
            &a.conversation_id,
            &a.conversation_ref,
            &a.task_id,
            &a.status,
            &a.task_text
        ),
        (
            &b.id,
            &b.profile,
            &b.mode,
            &b.principal,
            &b.conversation_id,
            &b.conversation_ref,
            &b.task_id,
            &b.status,
            &b.task_text
        )
    );
    assert_eq!(
        (
            a.iterations,
            a.tool_calls,
            a.model_calls,
            a.input_tokens,
            a.output_tokens,
            &a.result_preview,
            a.started_at,
            a.ended_at,
            a.approvals
        ),
        (
            b.iterations,
            b.tool_calls,
            b.model_calls,
            b.input_tokens,
            b.output_tokens,
            &b.result_preview,
            b.started_at,
            b.ended_at,
            b.approvals
        )
    );
    assert_eq!(
        (
            a.approval_reachable,
            &a.started_by,
            &a.profile_snapshot,
            &a.effective_tools,
            &a.model
        ),
        (
            b.approval_reachable,
            &b.started_by,
            &b.profile_snapshot,
            &b.effective_tools,
            &b.model
        )
    );
    assert_eq!(fresh.deadline_at, read.deadline_at);
}

#[tokio::test]
async fn the_start_gate_bounds_holders_and_the_wait_covers_the_permit() {
    let w = world().await;
    assert_eq!(
        (
            agent_run::api_start_gate_permits(2),
            agent_run::api_start_gate_permits(10),
            agent_run::api_start_gate_permits(40)
        ),
        (1, 2, 10)
    );
    let gate = agent_run::ApiStartGate::new(1);
    let held = agent_run::lock_api_start(&w.pool, &gate, w.alice, Duration::from_secs(1))
        .await
        .unwrap()
        .unwrap();
    // Another principal (no advisory conflict) still waits for the permit, and gives up on time.
    let began = std::time::Instant::now();
    assert!(
        agent_run::lock_api_start(&w.pool, &gate, w.bob, Duration::from_millis(200))
            .await
            .unwrap()
            .is_err()
    );
    assert!(began.elapsed() < Duration::from_secs(2));
    held.unlock().await;
    assert!(
        agent_run::lock_api_start(&w.pool, &gate, w.bob, Duration::from_millis(200))
            .await
            .unwrap()
            .is_ok(),
        "the permit came back"
    );
}

/// S6-1: a same-user waiter holds no permit, the timeout kind says whose fault it was, and the per-principal map empties again.
#[tokio::test]
async fn a_same_user_waiter_holds_no_permit_and_the_principal_map_empties() {
    use agent_run::StartLockTimeout::{Busy, SamePrincipal};
    let w = world().await;
    let gate = agent_run::ApiStartGate::new(2);
    let held = agent_run::lock_api_start(&w.pool, &gate, w.alice, Duration::from_secs(1))
        .await
        .unwrap()
        .unwrap();
    // Three more starts of alice queue on her turn; none holds a permit.
    let waiters: Vec<_> = (0..3)
        .map(|_| {
            let (pool, gate, alice) = (w.pool.clone(), gate.clone(), w.alice);
            tokio::spawn(async move {
                agent_run::lock_api_start(&pool, &gate, alice, Duration::from_millis(600))
                    .await
                    .unwrap()
                    .err()
            })
        })
        .collect();
    tokio::time::sleep(Duration::from_millis(150)).await;
    let bobs = agent_run::lock_api_start(&w.pool, &gate, w.bob, Duration::from_millis(300))
        .await
        .unwrap();
    assert!(
        bobs.is_ok(),
        "bob finds the second permit free although alice has three waiters"
    );
    bobs.ok().unwrap().unlock().await;
    for t in waiters {
        assert_eq!(
            t.await.unwrap(),
            Some(SamePrincipal),
            "a same-user wait that runs out is the same-principal timeout"
        );
    }
    held.unlock().await;
    // Both permits taken by other principals: a third principal's timeout is Busy, not same-principal.
    let a = agent_run::lock_api_start(&w.pool, &gate, w.alice, Duration::from_secs(1))
        .await
        .unwrap()
        .unwrap();
    let b = agent_run::lock_api_start(&w.pool, &gate, w.bob, Duration::from_secs(1))
        .await
        .unwrap()
        .unwrap();
    let carol = uuid::Uuid::new_v4();
    assert_eq!(
        agent_run::lock_api_start(&w.pool, &gate, carol, Duration::from_millis(200))
            .await
            .unwrap()
            .err(),
        Some(Busy)
    );
    a.unlock().await;
    b.unlock().await;
    assert_eq!(
        gate.map_len(),
        0,
        "no principal entry outlives its last holder or waiter"
    );
}

/// A start cancelled (its future dropped) while it waits on the per-principal mutex, or on the permit, leaves the gate idle: the permit
/// count is back to full and no principal entry stays in the map.
#[tokio::test]
async fn a_start_cancelled_while_waiting_leaves_the_permits_and_the_principal_map_idle() {
    let w = world().await;
    let gate = agent_run::ApiStartGate::new(1);
    let held = agent_run::lock_api_start(&w.pool, &gate, w.alice, Duration::from_secs(1))
        .await
        .unwrap()
        .unwrap();
    // (a) cancelled on alice's own mutex, and (b) cancelled on the permit (bob has his own mutex but the one permit is alice's).
    let waiter = |principal: uuid::Uuid| {
        let (pool, gate) = (w.pool.clone(), gate.clone());
        tokio::spawn(async move {
            agent_run::lock_api_start(&pool, &gate, principal, Duration::from_secs(30)).await
        })
    };
    let (on_mutex, on_permit) = (waiter(w.alice), waiter(w.bob));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        gate.map_len(),
        2,
        "alice (holder and waiter share one entry) and bob (waiting for the permit)"
    );
    on_mutex.abort();
    on_permit.abort();
    let _ = on_mutex.await;
    let _ = on_permit.await;
    assert_eq!(gate.map_len(), 1, "only the holder's entry is left");
    held.unlock().await;
    assert_eq!(gate.map_len(), 0);
    // The single permit is back: a fresh start gets it at once.
    let again = agent_run::lock_api_start(&w.pool, &gate, w.bob, Duration::from_millis(500))
        .await
        .unwrap();
    assert!(again.is_ok(), "no permit leaked by the cancelled waiters");
    again.ok().unwrap().unlock().await;
    assert_eq!(gate.map_len(), 0);
}

#[tokio::test]
async fn set_result_preview_if_empty_never_overwrites() {
    let w = world().await;
    let run = api_run(&w, w.alice, "general").await;
    assert!(
        !agent_run::set_result_preview_if_empty(&w.pool, run, "x")
            .await
            .unwrap(),
        "a pending run is not written"
    );
    sqlx::query("UPDATE agent_run SET status = 'completed' WHERE id = $1")
        .bind(run)
        .execute(&w.pool)
        .await
        .unwrap();
    assert!(
        agent_run::set_result_preview_if_empty(&w.pool, run, "first")
            .await
            .unwrap()
    );
    assert!(
        !agent_run::set_result_preview_if_empty(&w.pool, run, "second")
            .await
            .unwrap()
    );
    let p: String = sqlx::query_scalar("SELECT result_preview FROM agent_run WHERE id = $1")
        .bind(run)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(p, "first");
}

#[tokio::test]
async fn api_runs_for_a_set_of_principals_cover_both_kinds_on_the_api_channel_only() {
    let w = world().await;
    let carol = insert_user(&w.pool, "carol", None, "active").await;
    let run = api_run(&w, w.alice, "general").await;
    let call = api_run(&w, w.bob, agent_run::TOOL_CALL_PROFILE).await;
    let other = api_run(&w, carol, "general").await;
    let chat = run_on(&w, "chat", w.alice, "general", StartedBy::Model).await;

    let rows = agent_run::list_api_runs_for(&w.pool, &[w.alice, w.bob], None, 50)
        .await
        .unwrap();
    let mut ids: Vec<Uuid> = rows.iter().map(|r| r.id).collect();
    ids.sort();
    let mut want = vec![run, call];
    want.sort();
    assert_eq!(ids, want, "both kinds, not carol's, not a chat run");
    assert!(rows
        .windows(2)
        .all(|p| (p[0].created_at, p[0].id) > (p[1].created_at, p[1].id)));
    let page = agent_run::list_api_runs_for(
        &w.pool,
        &[w.alice, w.bob],
        rows.first().map(|r| (r.created_at, r.id)),
        50,
    )
    .await
    .unwrap();
    assert_eq!(page.len(), 1);
    assert!(agent_run::list_api_runs_for(&w.pool, &[], None, 50)
        .await
        .unwrap()
        .is_empty());

    for id in [run, call] {
        assert!(agent_run::get_api_run_for(&w.pool, id, &[w.alice, w.bob])
            .await
            .unwrap()
            .is_some());
    }
    assert!(agent_run::get_api_run_for(&w.pool, run, &[w.bob])
        .await
        .unwrap()
        .is_none());
    assert!(
        agent_run::get_api_run_for(&w.pool, other, &[w.alice, w.bob])
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        agent_run::get_api_run_for(&w.pool, chat, &[w.alice])
            .await
            .unwrap()
            .is_none(),
        "not on the api channel"
    );
    let deadlines = agent_run::api_deadlines_for(&w.pool, &[w.alice, w.bob], &[run, call, other])
        .await
        .unwrap();
    let mut got: Vec<Uuid> = deadlines.iter().map(|(i, _)| *i).collect();
    got.sort();
    assert_eq!(got, want);
}
