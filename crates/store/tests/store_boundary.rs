//! The statements moved out of the coordinator in the store-boundary cycle (spec
//! `docs/specs/2026-11-30-v2-store-boundary.md` S7): the background subagent run's completion-attempt statements and the
//! parked-notice re-check, run on the caller's transaction over a pool of ONE connection (a hidden second acquisition
//! would hang, so each test is bounded by a timeout), and the single-statement reads and writes whose coordinator
//! coverage was partial.
use std::time::Duration;

use kubeclaw_store::conversation::{self, load_or_create_conversation, ConversationId};
use kubeclaw_store::secret_meta::{self, SecretMetaRow, SecretMode};
use kubeclaw_store::service::{self, NewService, ServiceScope, ServiceStatus};
use kubeclaw_store::task::{self, CreateOutcome, NewTask, TaskId};
use kubeclaw_store::{audit, identity, rbac, registry, PrincipalId};
use kubeclaw_test_support::fixtures::{grant_role, insert_channel, insert_user};
use serde_json::json;
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;
use uuid::Uuid;

const BOUND: Duration = Duration::from_secs(10);

async fn running_task(pool: &PgPool, principal: Uuid, conv: ConversationId) -> TaskId {
    let nt = NewTask {
        scope_from: None,
        budget: None,
        max_running_per_principal: kubeclaw_store::task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
        chain_depth: 0,
        source: "capability",
        id: None,
        global_cap: None,
        capability: "echo",
        external_id: "ext-1",
        principal: PrincipalId(principal),
        channel_instance: "chan-1",
        conversation_ref: "c1",
        conversation_id: conv.0,
        origin_turn_id: "turn-1",
        description: "d",
        deadline_seconds: 3600,
        refuse: None,
        origin_tool: None,
        parent: None,
    };
    match task::create_task(pool, &nt).await.unwrap() {
        CreateOutcome::Created(row) => row.id,
        other => panic!("expected Created, got {other:?}"),
    }
}

async fn show(conn: &mut sqlx::PgConnection, setting: &str) -> String {
    sqlx::query_scalar(&format!("SHOW {setting}"))
        .fetch_one(conn)
        .await
        .unwrap()
}

/// `task/agent.rs::attempt_in_tx`: both `SET LOCAL`s and the `FOR UPDATE` read run on the caller's transaction, on the
/// one connection of the pool, and the timeouts end with the transaction.
#[tokio::test]
async fn the_agent_attempt_statements_run_on_the_callers_transaction() {
    let (pool, _g) =
        kubeclaw_test_support::fresh_db_with(PgPoolOptions::new().max_connections(1)).await;
    tokio::time::timeout(BOUND, async {
        let alice = insert_user(&pool, "alice", None, "active").await;
        insert_channel(&pool, "chan-1", "none").await;
        let conv = load_or_create_conversation(&pool, "chan-1", "c1")
            .await
            .unwrap();
        let id = running_task(&pool, alice, conv).await;

        let mut tx = pool.begin().await.unwrap();
        task::set_local_attempt_timeouts(&mut tx).await.unwrap();
        assert_eq!(show(&mut tx, "lock_timeout").await, "2s");
        assert_eq!(show(&mut tx, "statement_timeout").await, "5s");
        let locked = task::lock_status_within_deadline(&mut tx, id)
            .await
            .unwrap();
        assert_eq!(locked, Some(("running".to_string(), true)));
        let gone = task::lock_status_within_deadline(&mut tx, TaskId(Uuid::new_v4()))
            .await
            .unwrap();
        assert_eq!(gone, None, "an erased task reads as None");
        tx.commit().await.unwrap();

        let mut conn = pool.acquire().await.unwrap();
        assert_ne!(
            show(&mut conn, "lock_timeout").await,
            "2s",
            "SET LOCAL ends with the transaction"
        );

        // A past deadline reads as (running, false).
        sqlx::query("UPDATE task SET deadline_at = now() - interval '1 minute' WHERE id = $1")
            .bind(id.0)
            .execute(&mut *conn)
            .await
            .unwrap();
        drop(conn);
        let mut tx = pool.begin().await.unwrap();
        let locked = task::lock_status_within_deadline(&mut tx, id)
            .await
            .unwrap();
        assert_eq!(locked, Some(("running".to_string(), false)));
        tx.rollback().await.unwrap();
    })
    .await
    .expect("a hidden pool acquisition would hang here");
}

/// `parked_notice.rs::deliver_one`: the access re-check between the claim and the delete runs on the caller's
/// transaction.
#[tokio::test]
async fn the_parked_notice_recheck_runs_on_the_callers_transaction() {
    let (pool, _g) =
        kubeclaw_test_support::fresh_db_with(PgPoolOptions::new().max_connections(1)).await;
    tokio::time::timeout(BOUND, async {
        insert_channel(&pool, "chan-1", "none").await;
        load_or_create_conversation(&pool, "chan-1", "c1")
            .await
            .unwrap();
        let mut tx = pool.begin().await.unwrap();
        for ((instance, conv), want) in [
            (("chan-1", "c1"), (true, true)),
            (("chan-1", "c2"), (true, false)),
            (("chan-x", "c1"), (false, false)),
        ] {
            let got =
                conversation::channel_instance_and_conversation_exist(&mut tx, instance, conv)
                    .await
                    .unwrap();
            assert_eq!(got, want, "{instance}/{conv}");
        }
        tx.commit().await.unwrap();
    })
    .await
    .expect("a hidden pool acquisition would hang here");
}

#[tokio::test]
async fn user_lookups() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice", None, "active").await;
    let bob: Uuid = sqlx::query_scalar(
        r#"INSERT INTO "user" (username, status, kind) VALUES ('svc:bob', 'disabled', 'service') RETURNING id"#,
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let carol = insert_user(&pool, "carol", None, "pending").await;
    sqlx::query(r#"UPDATE "user" SET password_hash = 'h' WHERE id = $1"#)
        .bind(carol)
        .execute(&pool)
        .await
        .unwrap();
    let nobody = Uuid::new_v4();

    assert_eq!(
        rbac::user_id_by_username(&pool, "alice").await.unwrap(),
        Some(alice)
    );
    assert_eq!(rbac::user_id_by_username(&pool, "zed").await.unwrap(), None);
    assert_eq!(
        rbac::username_by_id(&pool, alice).await.unwrap().as_deref(),
        Some("alice")
    );
    assert_eq!(rbac::username_by_id(&pool, nobody).await.unwrap(), None);
    let mut names = rbac::usernames_by_ids(&pool, &[alice, bob, nobody])
        .await
        .unwrap();
    names.sort();
    let mut want = vec![(alice, "alice".to_string()), (bob, "svc:bob".to_string())];
    want.sort();
    assert_eq!(names, want);

    assert_eq!(
        rbac::user_id_kind_by_username(&pool, "svc:bob")
            .await
            .unwrap(),
        Some((bob, "service".to_string()))
    );
    assert_eq!(
        rbac::user_id_kind_status_by_username(&pool, "svc:bob")
            .await
            .unwrap(),
        Some((bob, "service".to_string(), "disabled".to_string()))
    );
    assert_eq!(
        rbac::user_id_status_kind_by_username(&pool, "svc:bob")
            .await
            .unwrap(),
        Some((bob, "disabled".to_string(), "service".to_string()))
    );
    assert_eq!(
        rbac::user_status_by_id(&pool, carol)
            .await
            .unwrap()
            .as_deref(),
        Some("pending")
    );
    assert_eq!(
        rbac::user_is_active(&pool, alice).await.unwrap(),
        Some(true)
    );
    assert_eq!(
        rbac::user_is_active(&pool, carol).await.unwrap(),
        Some(false)
    );
    assert_eq!(rbac::user_is_active(&pool, nobody).await.unwrap(), None);
    let (active, _changed) = rbac::user_session_state(&pool, alice)
        .await
        .unwrap()
        .unwrap();
    assert!(active);
    assert_eq!(rbac::user_session_state(&pool, nobody).await.unwrap(), None);
    let (kind, status, _epoch) = rbac::user_kind_status_token_epoch(&pool, bob)
        .await
        .unwrap()
        .unwrap();
    assert_eq!((kind.as_str(), status.as_str()), ("service", "disabled"));
    let (id, hash, status, kind) = rbac::user_login_row_by_username(&pool, "carol")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (id, hash.as_deref(), status.as_str(), kind.as_str()),
        (carol, Some("h"), "pending", "human")
    );
    let (_, hash, _, kind) = rbac::user_login_row_by_username(&pool, "svc:bob")
        .await
        .unwrap()
        .unwrap();
    assert_eq!((hash, kind.as_str()), (None, "service"));

    assert!(rbac::user_is_human(&pool, alice).await.unwrap());
    assert!(!rbac::user_is_human(&pool, bob).await.unwrap());
    assert!(!rbac::user_is_human(&pool, nobody).await.unwrap());
    assert!(rbac::user_is_active_human(&pool, alice).await.unwrap());
    assert!(
        !rbac::user_is_active_human(&pool, carol).await.unwrap(),
        "pending"
    );
    assert!(
        !rbac::user_is_active_human(&pool, bob).await.unwrap(),
        "service"
    );

    let row = rbac::user_row_by_username(&pool, "carol")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (row.0, row.1.as_str(), row.2.as_str()),
        (carol, "carol", "pending")
    );
    assert_eq!(
        rbac::user_row_by_username(&pool, "zed").await.unwrap(),
        None
    );
}

#[tokio::test]
async fn the_user_list_pages_by_username_and_filters() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    for (name, status) in [("u-a", "active"), ("u-b", "disabled"), ("u-c", "active")] {
        insert_user(&pool, name, None, status).await;
    }
    let names = |rows: Vec<rbac::UserRow>| -> Vec<String> {
        rows.into_iter()
            .map(|r| r.1)
            .filter(|n| n.starts_with("u-"))
            .collect()
    };
    let all = rbac::list_users_page(&pool, None, 100, None, None, None)
        .await
        .unwrap();
    assert_eq!(names(all), ["u-a", "u-b", "u-c"]);
    let after = rbac::list_users_page(&pool, Some("u-a".into()), 1, None, None, None)
        .await
        .unwrap();
    assert_eq!(names(after), ["u-b"], "keyset after u-a, limit 1");
    let active = rbac::list_users_page(&pool, None, 100, Some("active".into()), None, None)
        .await
        .unwrap();
    assert_eq!(names(active), ["u-a", "u-c"]);
    let future = chrono::Utc::now() + chrono::Duration::hours(1);
    let none = rbac::list_users_page(&pool, None, 100, None, Some(future), None)
        .await
        .unwrap();
    assert!(names(none).is_empty(), "since in the future");
    // `until` is exclusive: a window ending in the past excludes everyone created now.
    let past = chrono::Utc::now() - chrono::Duration::hours(1);
    let none = rbac::list_users_page(&pool, None, 100, None, None, Some(past))
        .await
        .unwrap();
    assert!(names(none).is_empty(), "until in the past");
}

#[tokio::test]
async fn channel_instance_reads() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "chan-1", "none").await;
    insert_channel(&pool, "hook-1", "signed_webhook").await;
    sqlx::query("INSERT INTO role (id, name) VALUES (gen_random_uuid(), 'cap')")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE channel_instance SET credential_ref = 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', ceiling_role = 'cap', \
         verification_credential = 'cred', verification_namespace = 'ns' WHERE id = 'hook-1'",
    )
    .execute(&pool)
    .await
    .unwrap();
    grant_role(&pool, "channel_instance", "chan-1", "tool:echo").await;

    assert!(registry::channel_instance_exists(&pool, "chan-1")
        .await
        .unwrap());
    assert!(!registry::channel_instance_exists(&pool, "nope")
        .await
        .unwrap());
    assert_eq!(
        registry::channel_instance_credential_ref(&pool, "chan-1")
            .await
            .unwrap(),
        Some(None)
    );
    assert_eq!(
        registry::channel_instance_credential_ref(&pool, "hook-1")
            .await
            .unwrap(),
        Some(Some("a".repeat(64)))
    );
    assert_eq!(
        registry::channel_instance_credential_ref(&pool, "nope")
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        registry::signed_webhook_config(&pool, "hook-1")
            .await
            .unwrap(),
        Some((
            Some(json!({})),
            Some("cred".to_string()),
            Some("ns".to_string())
        ))
    );
    assert_eq!(
        registry::signed_webhook_config(&pool, "nope")
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        registry::channel_verification_and_ceiling_role(&pool, "hook-1")
            .await
            .unwrap(),
        Some(("signed_webhook".to_string(), Some("cap".to_string())))
    );
    assert_eq!(
        registry::channel_verification_and_ceiling_role(&pool, "chan-1")
            .await
            .unwrap(),
        Some(("none".to_string(), None))
    );
    let roles = registry::channel_instance_roles_of_type(&pool, "chan-1-type")
        .await
        .unwrap();
    assert_eq!(roles.len(), 1, "{roles:?}");
    assert_eq!(roles[0].0, "chan-1");
    assert!(roles[0].1.starts_with("r-"), "{roles:?}");
    assert!(
        registry::channel_instance_roles_of_type(&pool, "hook-1-type")
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        registry::existing_capability_names(&pool, &["nope".to_string()])
            .await
            .unwrap()
            .is_empty()
    );
    registry::load_tool_manifest_sql_rows(&pool).await.unwrap();
}

#[tokio::test]
async fn identity_conversation_and_task_reads() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice", None, "active").await;
    insert_channel(&pool, "chan-1", "none").await;
    sqlx::query("INSERT INTO identity (provider, subject, user_id, needs_relink) VALUES ('channel:chan-1', 's1', $1, true)")
        .bind(alice)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        identity::needs_relink_flag(&pool, "channel:chan-1", "s1")
            .await
            .unwrap(),
        Some(true)
    );
    assert_eq!(
        identity::needs_relink_flag(&pool, "channel:chan-1", "s2")
            .await
            .unwrap(),
        None
    );

    let conv = load_or_create_conversation(&pool, "chan-1", "c1")
        .await
        .unwrap();
    assert_eq!(
        conversation::conversation_kind(&pool, conv.0)
            .await
            .unwrap(),
        Some(None)
    );
    conversation::record_kind(&pool, conv, 1).await.unwrap();
    assert_eq!(
        conversation::conversation_kind(&pool, conv.0)
            .await
            .unwrap(),
        Some(Some(1))
    );
    assert_eq!(
        conversation::conversation_kind(&pool, Uuid::new_v4())
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        conversation::conversation_kind_by_ref(&pool, "chan-1", "c1")
            .await
            .unwrap(),
        Some(Some(1))
    );
    assert_eq!(
        conversation::conversation_kind_by_ref(&pool, "chan-1", "c9")
            .await
            .unwrap(),
        None
    );

    // A synthetic tool_result is written once; a tool row answering the id after `after_id` suppresses it.
    let content =
        json!([{"type": "tool_result", "tool_use_id": "tu-1", "content": "x", "is_error": true}]);
    assert_eq!(
        conversation::insert_tool_result_unless_answered(&pool, conv, &content, "tu-1", 0, None)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        conversation::insert_tool_result_unless_answered(&pool, conv, &content, "tu-1", 0, None)
            .await
            .unwrap(),
        0
    );
    let newest: i64 = sqlx::query_scalar("SELECT max(id) FROM message")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        conversation::insert_tool_result_unless_answered(
            &pool, conv, &content, "tu-1", newest, None
        )
        .await
        .unwrap(),
        1,
        "only rows after `after_id` count"
    );

    let id = running_task(&pool, alice, conv).await;
    assert_eq!(
        task::running_task_ids_of_principal(&pool, alice)
            .await
            .unwrap(),
        [id.0]
    );
    assert!(task::running_task_ids_of_principal(&pool, Uuid::new_v4())
        .await
        .unwrap()
        .is_empty());
}

fn svc(name: &str, owner: Option<Uuid>, status: ServiceStatus) -> NewService {
    NewService {
        name: name.into(),
        owner_user_id: owner,
        // Per-user scope (an owner-less one is an operator template): no shared secret needed.
        scope: ServiceScope::PerUser,
        host: "api.acme.test".into(),
        port: 443,
        path_prefix: String::new(),
        position: json!({"type": "bearer"}),
        shared_secret: None,
        status,
        origin_instance: None,
        origin_conversation: None,
        created_by: "admin:root".into(),
    }
}

fn managed(owner: Option<Uuid>, key: &str) -> SecretMetaRow {
    SecretMetaRow {
        owner_user_id: owner,
        key: key.into(),
        mode: SecretMode::Managed,
        external_ref: None,
        version: 1,
        updated_at: chrono::Utc::now(),
        updated_by: "admin:root".into(),
    }
}

#[tokio::test]
async fn service_and_secret_meta_reads_and_the_reaper_selections() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice", None, "active").await;
    // An orphan owner: the user row is deleted after its rows are written (service and secret_meta have no FK to it).
    let ghost = insert_user(&pool, "ghost", None, "active").await;
    let op = service::insert_service(&pool, &svc("op", None, ServiceStatus::Active))
        .await
        .unwrap();
    let mine = service::insert_service(&pool, &svc("mine", Some(alice), ServiceStatus::Active))
        .await
        .unwrap();
    let doomed =
        service::insert_service(&pool, &svc("doomed", Some(alice), ServiceStatus::Deleting))
            .await
            .unwrap();
    let orphan = service::insert_service(&pool, &svc("orphan", Some(ghost), ServiceStatus::Active))
        .await
        .unwrap();
    let key = mine.id.to_string();
    secret_meta::upsert_managed_secret_meta(&pool, &managed(Some(ghost), &key))
        .await
        .unwrap();
    sqlx::query(r#"DELETE FROM "user" WHERE id = $1"#)
        .bind(ghost)
        .execute(&pool)
        .await
        .unwrap();

    assert_eq!(
        service::operator_service_names(&pool).await.unwrap(),
        ["op"]
    );
    let mut owned = service::service_ids_owned_by(&pool, alice).await.unwrap();
    owned.sort();
    let mut want = vec![mine.id, doomed.id];
    want.sort();
    assert_eq!(owned, want);
    assert_eq!(
        service::deleting_service_ids(&pool, 10).await.unwrap(),
        [doomed.id]
    );
    assert_eq!(
        service::orphaned_service_ids(&pool, 10).await.unwrap(),
        [orphan.id]
    );
    assert!(
        service::deleting_service_ids(&pool, 0)
            .await
            .unwrap()
            .is_empty(),
        "LIMIT binds"
    );

    secret_meta::upsert_managed_secret_meta(&pool, &managed(Some(alice), &key))
        .await
        .unwrap();
    secret_meta::upsert_managed_secret_meta(&pool, &managed(None, &op.id.to_string()))
        .await
        .unwrap();
    secret_meta::upsert_managed_secret_meta(&pool, &managed(Some(alice), "no-such-service"))
        .await
        .unwrap();
    assert_eq!(
        secret_meta::per_user_key_counts(&pool, &[key.clone(), op.id.to_string()])
            .await
            .unwrap(),
        [(key.clone(), 2)],
        "per-user rows only"
    );
    let mut keys = secret_meta::keys_owned_by(&pool, alice).await.unwrap();
    keys.sort();
    let mut want = vec![key.clone(), "no-such-service".to_string()];
    want.sort();
    assert_eq!(keys, want);
    let mut owners = secret_meta::owners_of_key(&pool, &key).await.unwrap();
    owners.sort();
    let mut want = vec![alice, ghost];
    want.sort();
    assert_eq!(owners, want);

    // Nothing is stray inside the grace window; with a zero grace: the ghost's key and the key with no service row.
    assert!(secret_meta::stray_user_keys(&pool, 10, 3600.0)
        .await
        .unwrap()
        .is_empty());
    sqlx::query("UPDATE secret_meta SET updated_at = now() - interval '1 minute'")
        .execute(&pool)
        .await
        .unwrap();
    let mut stray = secret_meta::stray_user_keys(&pool, 10, 0.0).await.unwrap();
    stray.sort();
    let mut want = vec![(ghost, key.clone()), (alice, "no-such-service".to_string())];
    want.sort();
    assert_eq!(stray, want);
    // Touching a key moves it back inside the grace window.
    let touched = secret_meta::touch_user_key(&pool, ghost, &key)
        .await
        .unwrap();
    assert_eq!(touched.rows_affected(), 1);
    assert_eq!(
        secret_meta::stray_user_keys(&pool, 10, 30.0).await.unwrap(),
        [(alice, "no-such-service".to_string())]
    );
}

#[tokio::test]
async fn the_moved_audit_inserts_write_their_rows() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice", None, "active").await;
    let run = Uuid::new_v4();
    audit::insert_schedule_deny_audit(&pool, alice, "schedule:s1", "principal was deactivated")
        .await
        .unwrap();
    audit::insert_tool_output_rule_audit(
        &pool,
        Some(alice),
        "tool_output_rule:-",
        "deny",
        "scan overrun: t",
        Some(run),
    )
    .await
    .unwrap();
    audit::insert_turn_cancel_audit(
        &pool,
        None,
        "turn:t1",
        "admin",
        "turn cancelled by admin x",
        "t1",
    )
    .await
    .unwrap();
    type Row = (
        Option<Uuid>,
        String,
        String,
        String,
        String,
        Option<String>,
        Option<String>,
        bool,
    );
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT principal, verb, resource, verdict, reason, via, turn_id, created_at IS NOT NULL \
         FROM authz_audit WHERE resource IN ('schedule:s1', 'tool_output_rule:-', 'turn:t1') ORDER BY id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let s = |v: &str| v.to_string();
    assert_eq!(
        rows,
        vec![
            (
                Some(alice),
                s("invoke"),
                s("schedule:s1"),
                s("deny"),
                s("principal was deactivated"),
                None,
                None,
                true
            ),
            (
                Some(alice),
                s("invoke"),
                s("tool_output_rule:-"),
                s("deny"),
                s("scan overrun: t"),
                Some(s("tool_output_rules")),
                None,
                true
            ),
            (
                None,
                s("admin"),
                s("turn:t1"),
                s("allow"),
                s("turn cancelled by admin x"),
                None,
                Some(s("t1")),
                true
            ),
        ]
    );
    let agent_run: Option<Uuid> = sqlx::query_scalar(
        "SELECT agent_run_id FROM authz_audit WHERE resource = 'tool_output_rule:-'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(agent_run, Some(run));
}
