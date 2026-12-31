//! #50: `conversation::erase` (docs/specs/2026-10-14-v2-conversation-deletion.md section 3.3 and the erasure inventory).

use kubeclaw_store::attachment::insert_blob;
use kubeclaw_store::conversation::{
    append_message, append_user_message_with_attachments, erase, insert_summary_if_newer,
    load_or_create_conversation,
};
use kubeclaw_store::schedule::{create_schedule, Trigger};
use kubeclaw_store::{PrincipalId, ANONYMOUS_PRINCIPAL};
use sqlx::PgPool;
use uuid::Uuid;

const REF: &str = "room-secret-+15551234567";

fn sha(b: &[u8]) -> String {
    use sha2::Digest;
    format!("{:x}", sha2::Sha256::digest(b))
}

async fn db() -> (PgPool, kubeclaw_test_support::Guard) {
    kubeclaw_test_support::fresh_db_with(sqlx::postgres::PgPoolOptions::new().max_connections(5))
        .await
}

async fn insert_channel(pool: &PgPool, id: &str) {
    let ty = format!("{id}-type");
    sqlx::query(
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features) \
         VALUES ($1, $2, 'brokered', 'none', '{}'::jsonb)",
    )
    .bind(&ty)
    .bind(format!("registry.example/chan@sha256:{}", "0".repeat(64)))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO channel_instance (id, type, config, credential_ref) VALUES ($1, $2, '{}'::jsonb, NULL)")
        .bind(id)
        .bind(&ty)
        .execute(pool)
        .await
        .unwrap();
}

async fn count(pool: &PgPool, sql: &str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

/// A message with one attachment in `(instance, conv_ref)`; returns (conversation uuid, sha256).
async fn conv_with_attachment(
    pool: &PgPool,
    instance: &str,
    conv_ref: &str,
    bytes: &[u8],
) -> (Uuid, String) {
    let conv = load_or_create_conversation(pool, instance, conv_ref)
        .await
        .unwrap();
    let s = sha(bytes);
    insert_blob(pool, instance, &s, "image/png", bytes.len() as i64, bytes)
        .await
        .unwrap();
    let content = serde_json::json!([
        {"type": "text", "text": "secret words"},
        {"type": "kubeclaw_attachment", "sha256": s, "mime": "image/png", "size": bytes.len()}
    ]);
    append_user_message_with_attachments(
        pool,
        conv,
        &content,
        instance,
        &[s.clone()],
        Some("alice"),
    )
    .await
    .unwrap();
    append_message(pool, conv, "assistant", &serde_json::json!("reply"), None)
        .await
        .unwrap();
    (conv.0, s)
}

#[allow(clippy::too_many_arguments)]
async fn insert_task(
    pool: &PgPool,
    key: &str,
    instance: &str,
    conv_ref: &str,
    conv: Option<Uuid>,
    status: &str,
) -> Uuid {
    // Shapes per CHECKs task_ended_shape / task_cancel_shape / task_result_shape / task_delivery_shape.
    let (ended, delivery, is_err, preview, content, cancelled_by): (
        bool,
        &str,
        Option<bool>,
        Option<&str>,
        Option<serde_json::Value>,
        Option<&str>,
    ) = match status {
        "running" => (false, "none", None, None, None, None),
        "completed" => (
            true,
            "pending",
            Some(false),
            Some("secret preview"),
            Some(serde_json::json!({"x": "secret"})),
            None,
        ),
        "failed" => (
            true,
            "undeliverable",
            Some(true),
            Some("secret failure"),
            Some(serde_json::json!({"x": "secret"})),
            None,
        ),
        "cancelled" => (true, "none", None, None, None, Some("admin:x")),
        other => panic!("{other}"),
    };
    sqlx::query_scalar(
        "INSERT INTO task (source, capability, external_id, external_key, principal, channel_instance_id, conversation_ref, \
                           conversation_id, origin_turn_id, description, status, delivery_status, deadline_at, ended_at, \
                           cancelled_by, result_is_error, result_preview, result_content) \
         VALUES ('capability', 'cap', $1, $1, $2, $3, $4, $5, 't0', 'summarise the secret thing', $6, $7, \
                 now() + interval '1 hour', CASE WHEN $8 THEN now() END, $9, $10, $11, $12) RETURNING id",
    )
    .bind(key)
    .bind(ANONYMOUS_PRINCIPAL)
    .bind(instance)
    .bind(conv_ref)
    .bind(conv)
    .bind(status)
    .bind(delivery)
    .bind(ended)
    .bind(cancelled_by)
    .bind(is_err)
    .bind(preview)
    .bind(content)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn erase_cascades_the_transcript_summary_and_attachment_links_and_counts_them() {
    let (pool, _c) = db().await;
    insert_channel(&pool, "chan-a").await;
    let (conv, _s) = conv_with_attachment(&pool, "chan-a", REF, b"png-bytes-1").await;
    let first: i64 = count(&pool, "SELECT min(id) FROM message").await;
    insert_summary_if_newer(
        &pool,
        kubeclaw_store::conversation::ConversationId(conv),
        "summary",
        first,
        10,
        &[first], 0, None,
    )
    .await
    .unwrap();
    let counts = erase(&pool, "chan-a", REF).await.unwrap().expect("existed");
    assert_eq!(counts.conversation_id, conv);
    assert_eq!(
        (counts.messages, counts.attachments, counts.blobs),
        (2, 1, 1)
    );
    for t in [
        "conversation",
        "message",
        "message_attachment",
        "conversation_summary",
        "blob",
    ] {
        assert_eq!(
            count(&pool, &format!("SELECT count(*) FROM {t}")).await,
            0,
            "{t}"
        );
    }
}

#[tokio::test]
async fn a_blob_shared_with_a_surviving_conversation_is_kept_and_an_unshared_one_is_deleted() {
    let (pool, _c) = db().await;
    insert_channel(&pool, "chan-a").await;
    let (_c1, shared) = conv_with_attachment(&pool, "chan-a", REF, b"shared-bytes").await;
    // A second conversation of the SAME instance references the same bytes plus a private blob.
    let conv2 = load_or_create_conversation(&pool, "chan-a", "other-room")
        .await
        .unwrap();
    let private = sha(b"private-bytes");
    insert_blob(&pool, "chan-a", &private, "image/png", 13, b"private-bytes")
        .await
        .unwrap();
    insert_blob(&pool, "chan-a", &shared, "image/png", 12, b"shared-bytes")
        .await
        .unwrap();
    let content = serde_json::json!([
        {"type": "kubeclaw_attachment", "sha256": shared, "mime": "image/png", "size": 12},
        {"type": "kubeclaw_attachment", "sha256": private, "mime": "image/png", "size": 13}
    ]);
    append_user_message_with_attachments(
        &pool,
        conv2,
        &content,
        "chan-a",
        &[shared.clone(), private.clone()],
        None,
    )
    .await
    .unwrap();
    // Erase the OTHER conversation first: its private blob goes, the shared one stays for REF's conversation.
    let c = erase(&pool, "chan-a", "other-room").await.unwrap().unwrap();
    assert_eq!(c.blobs, 1);
    let left: Vec<String> = sqlx::query_scalar("SELECT sha256 FROM blob ORDER BY sha256")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(left, vec![shared.clone()]);
    // Now erase REF: the last reference goes, so does the blob.
    assert_eq!(erase(&pool, "chan-a", REF).await.unwrap().unwrap().blobs, 1);
    assert_eq!(count(&pool, "SELECT count(*) FROM blob").await, 0);
}

#[tokio::test]
async fn another_instances_conversation_with_the_same_ref_and_the_same_bytes_is_untouched() {
    let (pool, _c) = db().await;
    insert_channel(&pool, "chan-a").await;
    insert_channel(&pool, "chan-b").await;
    conv_with_attachment(&pool, "chan-a", REF, b"same-bytes").await;
    conv_with_attachment(&pool, "chan-b", REF, b"same-bytes").await;
    assert!(erase(&pool, "chan-a", "never-existed")
        .await
        .unwrap()
        .is_none());
    erase(&pool, "chan-a", REF).await.unwrap().unwrap();
    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM conversation WHERE channel_instance_id = 'chan-b'"
        )
        .await,
        1
    );
    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM blob WHERE channel_instance_id = 'chan-b'"
        )
        .await,
        1
    );
    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM message_attachment WHERE channel_instance_id = 'chan-b'"
        )
        .await,
        1
    );
    // A second erase of the same ref is None (idempotent for the caller).
    assert!(erase(&pool, "chan-a", REF).await.unwrap().is_none());
}

#[tokio::test]
async fn tasks_lose_their_content_but_keep_their_shape_and_running_ones_are_cancelled_and_audited()
{
    let (pool, _c) = db().await;
    insert_channel(&pool, "chan-a").await;
    insert_channel(&pool, "chan-b").await;
    let (conv, _) = conv_with_attachment(&pool, "chan-a", REF, b"x").await;
    let running = insert_task(&pool, "t-run", "chan-a", REF, Some(conv), "running").await;
    let completed = insert_task(&pool, "t-done", "chan-a", REF, Some(conv), "completed").await;
    let failed = insert_task(&pool, "t-fail", "chan-a", REF, Some(conv), "failed").await;
    let cancelled = insert_task(&pool, "t-canc", "chan-a", REF, Some(conv), "cancelled").await;
    // Matched by ref alone (conversation_id already NULL) and an unrelated instance's task with the same ref.
    let by_ref = insert_task(&pool, "t-ref", "chan-a", REF, None, "completed").await;
    let foreign = insert_task(&pool, "t-foreign", "chan-b", REF, None, "completed").await;
    let counts = erase(&pool, "chan-a", REF).await.unwrap().unwrap();
    assert_eq!(counts.tasks_scrubbed, 5);

    let placeholder = format!("erased:{conv}");
    type Row = (
        String,
        String,
        Option<String>,
        Option<serde_json::Value>,
        String,
        Option<String>,
        bool,
        Option<Uuid>,
    );
    let row = |id: Uuid| {
        let pool = pool.clone();
        async move {
            sqlx::query_as::<_, Row>(
                "SELECT status, description, result_preview, result_content, conversation_ref, cancelled_by, \
                        ended_at IS NOT NULL, conversation_id FROM task WHERE id = $1",
            )
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    let r = row(running).await;
    assert_eq!(
        (r.0.as_str(), r.5.as_deref(), r.6, r.7),
        ("cancelled", Some("system:conversation_deleted"), true, None)
    );
    assert_eq!(
        (r.1.as_str(), r.2, r.3, r.4.as_str()),
        ("[erased]", None, None, placeholder.as_str())
    );
    for id in [completed, failed, by_ref] {
        let r = row(id).await;
        assert!(
            r.0 == "completed" || r.0 == "failed",
            "status untouched: {}",
            r.0
        );
        assert_eq!(
            (r.1.as_str(), r.2.as_deref(), r.3, r.4.as_str()),
            ("[erased]", Some("[erased]"), None, placeholder.as_str())
        );
        assert!(r.6, "ended_at untouched");
    }
    let c = row(cancelled).await;
    assert_eq!(
        (c.0.as_str(), c.5.as_deref()),
        ("cancelled", Some("admin:x")),
        "an already-cancelled row keeps its canceller"
    );
    assert_eq!(
        (c.1.as_str(), c.4.as_str()),
        ("[erased]", placeholder.as_str())
    );
    let f = row(foreign).await;
    assert_eq!(
        (f.1.as_str(), f.4.as_str()),
        ("summarise the secret thing", REF),
        "another instance's task is untouched"
    );
    assert_eq!(f.2.as_deref(), Some("secret preview"));
    // The trigger audited the running task (and only it).
    assert_eq!(
        count(
            &pool,
            &format!("SELECT count(*) FROM authz_audit WHERE resource = 'task:{running}'")
        )
        .await,
        1
    );
}

#[tokio::test]
async fn schedules_are_cancelled_with_the_pair_their_prompt_cleared_and_the_ref_overwritten() {
    let (pool, _c) = db().await;
    insert_channel(&pool, "chan-a").await;
    insert_channel(&pool, "chan-b").await;
    let (conv, _) = conv_with_attachment(&pool, "chan-a", REF, b"x").await;
    let at = chrono::Utc::now() + chrono::Duration::hours(1);
    let p = PrincipalId(ANONYMOUS_PRINCIPAL);
    let live = create_schedule(
        &pool,
        p,
        "chan-a",
        REF,
        "remind me about the secret",
        Trigger::OneShot(at),
    )
    .await
    .unwrap();
    let already = create_schedule(&pool, p, "chan-a", REF, "old prompt", Trigger::OneShot(at))
        .await
        .unwrap();
    let foreign = create_schedule(&pool, p, "chan-b", REF, "keep me", Trigger::OneShot(at))
        .await
        .unwrap();
    sqlx::query(
        "UPDATE schedule SET cancelled_at = now(), cancelled_by = 'admin:someone' WHERE id = $1",
    )
    .bind(already.0)
    .execute(&pool)
    .await
    .unwrap();
    let counts = erase(&pool, "chan-a", REF).await.unwrap().unwrap();
    assert_eq!(counts.schedules_cancelled, 1, "only the live one counts");
    let get = |id: Uuid| {
        let pool = pool.clone();
        async move {
            sqlx::query_as::<_, (String, String, bool, Option<String>)>(
                "SELECT payload, conversation_ref, cancelled_at IS NOT NULL, cancelled_by FROM schedule WHERE id = $1",
            )
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    let placeholder = format!("erased:{conv}");
    let l = get(live.0).await;
    assert_eq!(
        (l.0.as_str(), l.1.as_str(), l.2, l.3.as_deref()),
        (
            "",
            placeholder.as_str(),
            true,
            Some("system:conversation_deleted")
        )
    );
    let a = get(already.0).await;
    assert_eq!(
        (a.0.as_str(), a.2, a.3.as_deref()),
        ("", true, Some("admin:someone"))
    );
    let f = get(foreign.0).await;
    assert_eq!((f.0.as_str(), f.1.as_str(), f.2), ("keep me", REF, false));
}

#[tokio::test]
async fn service_origin_and_pending_link_code_refs_are_nulled() {
    let (pool, _c) = db().await;
    insert_channel(&pool, "chan-a").await;
    conv_with_attachment(&pool, "chan-a", REF, b"x").await;
    let svc: Uuid = sqlx::query_scalar(
        "INSERT INTO service (id, name, owner_user_id, scope, host, port, path_prefix, position, status, origin_instance, \
                              origin_conversation, created_by, created_at, updated_at) \
         VALUES (gen_random_uuid(), 'acme', NULL, 'per_user', 'api.acme.test', 443, '', '{\"type\":\"bearer\"}'::jsonb, \
                 'active', 'chan-a', $1, 'test', now(), now()) RETURNING id",
    )
    .bind(REF)
    .fetch_one(&pool)
    .await
    .unwrap();
    let code: Uuid = sqlx::query_scalar(
        "INSERT INTO link_code (instance_id, target_native_identity, requester_user_id, requested_via, code_hash, \
                                pending_conversation_ref, expires_at) \
         VALUES ('chan-a', 'alice', $1, 'test', '\\x00', $2, now() + interval '1 hour') RETURNING id",
    )
    .bind(ANONYMOUS_PRINCIPAL)
    .bind(REF)
    .fetch_one(&pool)
    .await
    .unwrap();
    erase(&pool, "chan-a", REF).await.unwrap().unwrap();
    let (oi, oc): (Option<String>, Option<String>) =
        sqlx::query_as("SELECT origin_instance, origin_conversation FROM service WHERE id = $1")
            .bind(svc)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!((oi.as_deref(), oc), (Some("chan-a"), None));
    let pending: Option<String> =
        sqlx::query_scalar("SELECT pending_conversation_ref FROM link_code WHERE id = $1")
            .bind(code)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(pending, None);
}

#[tokio::test]
async fn the_audit_row_names_the_conversation_and_counts_and_no_audit_row_carries_the_ref() {
    let (pool, _c) = db().await;
    insert_channel(&pool, "chan-a").await;
    let (conv, _) = conv_with_attachment(&pool, "chan-a", REF, b"x").await;
    insert_task(&pool, "t-run", "chan-a", REF, Some(conv), "running").await;
    erase(&pool, "chan-a", REF).await.unwrap().unwrap();
    let (principal, verb, verdict, reason, via): (
        Option<Uuid>,
        String,
        String,
        String,
        Option<String>,
    ) = sqlx::query_as(
        "SELECT principal, verb, verdict, reason, via FROM authz_audit WHERE resource = $1",
    )
    .bind(format!("conversation:{conv}"))
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        (principal, verb.as_str(), verdict.as_str(), via.as_deref()),
        (None, "admin", "allow", Some("channel:chan-a"))
    );
    assert_eq!(
        reason,
        "conversation erased by channel instance chan-a: messages=2 attachments=1 blobs=1 tasks_scrubbed=1 schedules_cancelled=0 rationale_scrubbed=0"
    );
    assert_eq!(
        count(&pool, &format!("SELECT count(*) FROM authz_audit WHERE reason LIKE '%{REF}%' OR resource LIKE '%{REF}%'")).await,
        0,
        "the ref is PII and must not reach the audit log"
    );
    // A failed lookup writes nothing.
    let before = count(&pool, "SELECT count(*) FROM authz_audit").await;
    assert!(erase(&pool, "chan-a", REF).await.unwrap().is_none());
    assert_eq!(
        count(&pool, "SELECT count(*) FROM authz_audit").await,
        before
    );
}

#[tokio::test]
async fn erase_waits_for_the_channel_instance_advisory_lock() {
    let (pool, _c) = db().await;
    insert_channel(&pool, "chan-a").await;
    conv_with_attachment(&pool, "chan-a", REF, b"x").await;
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind("channel_instance:chan-a")
        .execute(&mut *tx)
        .await
        .unwrap();
    let p2 = pool.clone();
    let handle = tokio::spawn(async move { erase(&p2, "chan-a", REF).await });
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    assert!(!handle.is_finished(), "erase must block on the instance lock (a concurrent create_schedule/delete/rotate holds it)");
    tx.commit().await.unwrap();
    assert!(handle.await.unwrap().unwrap().is_some());
}

/// Pins the "scrub BEFORE delete" ordering: a task linked only by `conversation_id` (its ref differs) is reachable
/// solely while `conversation_id` is still set; after the DELETE the FK has nulled it.
#[tokio::test]
async fn a_task_linked_only_by_conversation_id_is_scrubbed() {
    let (pool, _c) = db().await;
    insert_channel(&pool, "chan-a").await;
    let (conv, _) = conv_with_attachment(&pool, "chan-a", REF, b"x").await;
    let t = insert_task(
        &pool,
        "t-id-only",
        "chan-a",
        "some-other-ref",
        Some(conv),
        "running",
    )
    .await;
    let counts = erase(&pool, "chan-a", REF).await.unwrap().unwrap();
    assert_eq!(counts.tasks_scrubbed, 1);
    let (status, desc, r): (String, String, String) =
        sqlx::query_as("SELECT status, description, conversation_ref FROM task WHERE id = $1")
            .bind(t)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        (status.as_str(), desc.as_str(), r.as_str()),
        ("cancelled", "[erased]", format!("erased:{conv}").as_str())
    );
}

#[tokio::test]
async fn lease_delivery_refuses_a_task_whose_conversation_was_erased() {
    let (pool, _c) = db().await;
    insert_channel(&pool, "chan-a").await;
    let (conv, _) = conv_with_attachment(&pool, "chan-a", REF, b"x").await;
    let id = insert_task(&pool, "t-lease", "chan-a", REF, Some(conv), "completed").await;
    let tid = kubeclaw_store::task::TaskId(id);
    // Due, so only the erased conversation can make the lease fail (a NULL next_attempt_at never leases).
    sqlx::query("UPDATE task SET next_attempt_at = now() - interval '1 second' WHERE id = $1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    erase(&pool, "chan-a", REF).await.unwrap().unwrap();
    assert!(
        !kubeclaw_store::task::lease_delivery(&pool, tid, 600)
            .await
            .unwrap(),
        "an erased conversation's task must not be leased"
    );
}

#[tokio::test]
async fn erase_by_id_erases_like_erase_and_audits_the_admin_actor_not_the_ref() {
    let (pool, _g) = db().await;
    insert_channel(&pool, "c1").await;
    let admin: Uuid = sqlx::query_scalar(
        r#"INSERT INTO "user" (username, status) VALUES ('adm','active') RETURNING id"#,
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let (conv, _sha) = conv_with_attachment(&pool, "c1", REF, b"bytes").await;
    assert_eq!(
        kubeclaw_store::conversation::conversation_slot(&pool, conv).await.unwrap(),
        Some(("c1".to_string(), REF.to_string()))
    );
    let c = kubeclaw_store::conversation::erase_by_id(&pool, conv, PrincipalId(admin))
        .await
        .unwrap()
        .expect("found");
    assert_eq!((c.messages, c.blobs), (2, 1));
    assert_eq!(count(&pool, "SELECT count(*) FROM conversation").await, 0);
    let (principal, via, reason): (Option<Uuid>, String, String) = sqlx::query_as(
        "SELECT principal, via, reason FROM authz_audit WHERE resource = $1",
    )
    .bind(format!("conversation:{conv}"))
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((principal, via.as_str()), (Some(admin), "admin"));
    assert!(!reason.contains(REF) && reason.starts_with("conversation erased by admin"));
    assert!(
        kubeclaw_store::conversation::erase_by_id(&pool, conv, PrincipalId(admin))
            .await
            .unwrap()
            .is_none(),
        "second call: unknown id"
    );
}

#[tokio::test]
async fn owned_conversation_ids_lists_only_that_owners_conversations() {
    let (pool, _g) = db().await;
    insert_channel(&pool, "c1").await;
    let mk = |n: &'static str| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, Uuid>(
                r#"INSERT INTO "user" (username, status) VALUES ($1,'active') RETURNING id"#,
            )
            .bind(n)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    let (a, b) = (mk("a").await, mk("b").await);
    let kubeclaw_store::conversation::Claimed::Owned(r1) =
        kubeclaw_store::conversation::claim_or_load(&pool, "c1", "r1", a, true).await.unwrap()
    else {
        panic!()
    };
    kubeclaw_store::conversation::claim_or_load(&pool, "c1", "r2", b, true).await.unwrap();
    assert_eq!(
        kubeclaw_store::conversation::owned_conversation_ids(&pool, a).await.unwrap(),
        vec![r1.id.0]
    );
}

#[tokio::test]
async fn conversation_erase_nulls_the_progress_note_and_keeps_its_time() {
    let (pool, _c) = db().await;
    insert_channel(&pool, "chan-a").await;
    let (conv, _) = conv_with_attachment(&pool, "chan-a", REF, b"x").await;
    let t = insert_task(&pool, "t-note", "chan-a", REF, Some(conv), "running").await;
    sqlx::query("UPDATE task SET progress_note = 'indexing', progress_at = now() WHERE id = $1")
        .bind(t)
        .execute(&pool)
        .await
        .unwrap();
    erase(&pool, "chan-a", REF).await.unwrap().unwrap();
    let (note, kept_time): (Option<String>, bool) =
        sqlx::query_as("SELECT progress_note, progress_at IS NOT NULL FROM task WHERE id = $1")
            .bind(t)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!((note, kept_time), (None, true));
}

use kubeclaw_store::conversation::ConversationId;
use kubeclaw_store::task::TaskId;
use kubeclaw_store::task_group::{self, JoinOutcome};

async fn group_for(pool: &PgPool, instance: &str, conv_ref: &str, conv: Uuid, keys: [&str; 2]) -> (Uuid, [TaskId; 2]) {
    let a = insert_task(pool, keys[0], instance, conv_ref, Some(conv), "running").await;
    let b = insert_task(pool, keys[1], instance, conv_ref, Some(conv), "completed").await;
    let ids = [TaskId(a), TaskId(b)];
    let out = task_group::join_group(pool, PrincipalId(ANONYMOUS_PRINCIPAL), instance, conv_ref, ConversationId(conv), &ids, 3600)
        .await
        .unwrap();
    let JoinOutcome::Joined { group } = out else { panic!("{out:?}") };
    (group, ids)
}

#[tokio::test]
async fn conversation_erase_leaves_no_task_group_row_or_ref_copy_and_spares_other_conversations() {
    let (pool, _c) = db().await;
    insert_channel(&pool, "chan-a").await;
    let (conv, _) = conv_with_attachment(&pool, "chan-a", REF, b"x").await;
    let (other, _) = conv_with_attachment(&pool, "chan-a", "other-room", b"y").await;
    let (g, ids) = group_for(&pool, "chan-a", REF, conv, ["g-a", "g-b"]).await;
    let (g_other, other_ids) = group_for(&pool, "chan-a", "other-room", other, ["o-a", "o-b"]).await;
    // a second group whose conversation_id is ANOTHER conversation but whose ref copy names the erased one: the ref form catches it
    sqlx::query("UPDATE task_group SET conversation_id = $2, conversation_ref = $3 WHERE id = $1")
        .bind(g_other)
        .bind(other)
        .bind(REF)
        .execute(&pool)
        .await
        .unwrap();
    let counts = erase(&pool, "chan-a", REF).await.unwrap().unwrap();
    assert_eq!(counts.task_groups_removed, 2, "the group of the conversation and the group carrying its ref copy");
    assert_eq!(count(&pool, &format!("SELECT count(*) FROM task_group WHERE id IN ('{g}', '{g_other}')")).await, 0);
    assert_eq!(
        count(&pool, &format!("SELECT count(*) FROM task_group WHERE conversation_ref = '{REF}'")).await,
        0,
        "no ref copy remains"
    );
    for id in ids.iter().chain(other_ids.iter()) {
        let gid: Option<Uuid> = sqlx::query_scalar("SELECT group_id FROM task WHERE id = $1").bind(id.0).fetch_one(&pool).await.unwrap();
        assert_eq!(gid, None, "members leave their group");
    }
    // positive control: a group in ANOTHER conversation (a different ref and conversation id) survives the erase above
    let third = conv_with_attachment(&pool, "chan-a", "third-room", b"z").await.0;
    let (g_third, third_ids) = group_for(&pool, "chan-a", "third-room", third, ["t-a", "t-b"]).await;
    assert_eq!(erase(&pool, "chan-a", "other-room").await.unwrap().unwrap().task_groups_removed, 0);
    assert_eq!(count(&pool, &format!("SELECT count(*) FROM task_group WHERE id = '{g_third}'")).await, 1, "unrelated group survives");
    let gid: Option<Uuid> = sqlx::query_scalar("SELECT group_id FROM task WHERE id = $1").bind(third_ids[0].0).fetch_one(&pool).await.unwrap();
    assert_eq!(gid, Some(g_third), "its members stay grouped");
}

#[tokio::test]
async fn plain_conversation_delete_cascades_the_group_and_cancels_running_members() {
    let (pool, _c) = db().await;
    insert_channel(&pool, "chan-a").await;
    let (conv, _) = conv_with_attachment(&pool, "chan-a", REF, b"x").await;
    let (g, ids) = group_for(&pool, "chan-a", REF, conv, ["p-a", "p-b"]).await;
    sqlx::query("DELETE FROM conversation WHERE id = $1").bind(conv).execute(&pool).await.unwrap();
    assert_eq!(count(&pool, &format!("SELECT count(*) FROM task_group WHERE id = '{g}'")).await, 0);
    let (status, gid, cid): (String, Option<Uuid>, Option<Uuid>) =
        sqlx::query_as("SELECT status, group_id, conversation_id FROM task WHERE id = $1").bind(ids[0].0).fetch_one(&pool).await.unwrap();
    assert_eq!((status.as_str(), gid, cid), ("cancelled", None, None), "the conversation_cancels_tasks trigger still runs");
    let completed_gid: Option<Uuid> = sqlx::query_scalar("SELECT group_id FROM task WHERE id = $1").bind(ids[1].0).fetch_one(&pool).await.unwrap();
    assert_eq!(completed_gid, None, "the completed member leaves the deleted group too");
}

#[tokio::test]
async fn erase_counts_and_removes_roster_rows() {
    let (pool, _g) = db().await;
    insert_channel(&pool, "c1").await;
    let u1 = insert_user(&pool, "m1").await;
    let u2 = insert_user(&pool, "m2").await;
    let doomed = load_or_create_conversation(&pool, "c1", "doomed").await.unwrap().0;
    let other = load_or_create_conversation(&pool, "c1", "other").await.unwrap().0;
    for (conv, u) in [(doomed, u1), (doomed, u2), (other, u1)] {
        sqlx::query("INSERT INTO conversation_member (conversation_id, principal, reported_at) VALUES ($1, $2, now())")
            .bind(conv)
            .bind(u)
            .execute(&pool)
            .await
            .unwrap();
    }
    let c = erase(&pool, "c1", "doomed").await.unwrap().expect("erased");
    assert_eq!(c.conversation_members_removed, 2);
    assert_eq!(count(&pool, &format!("SELECT count(*) FROM conversation_member WHERE conversation_id = '{doomed}'")).await, 0);
    assert_eq!(count(&pool, &format!("SELECT count(*) FROM conversation_member WHERE conversation_id = '{other}'")).await, 1);
    assert!(erase(&pool, "c1", "doomed").await.unwrap().is_none());
}

async fn insert_user(pool: &PgPool, name: &str) -> Uuid {
    sqlx::query_scalar(r#"INSERT INTO "user" (username, status) VALUES ($1, 'active') RETURNING id"#)
        .bind(name)
        .fetch_one(pool)
        .await
        .unwrap()
}

// ---- erasable_conversation_ids (data governance errata E1) ----

async fn user_with_identity(pool: &PgPool, name: &str, instance: &str, subject: &str) -> Uuid {
    let id: Uuid = sqlx::query_scalar(r#"INSERT INTO "user" (username, status) VALUES ($1,'active') RETURNING id"#)
        .bind(name)
        .fetch_one(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO identity (provider, subject, user_id) VALUES ($1, $2, $3)")
        .bind(format!("channel:{instance}"))
        .bind(subject)
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    id
}

/// A conversation of `kind` (raw adapter kind: 1 direct, 2 group) with one user message per entry of `senders`.
async fn conv_with_senders(pool: &PgPool, instance: &str, conv_ref: &str, kind: Option<i32>, senders: &[Option<&str>]) -> Uuid {
    let conv = load_or_create_conversation(pool, instance, conv_ref).await.unwrap();
    if let Some(k) = kind {
        kubeclaw_store::conversation::record_kind(pool, conv, k).await.unwrap();
    }
    for s in senders {
        kubeclaw_store::conversation::append_message_from(pool, conv, "user", &serde_json::json!("hi"), None, *s)
            .await
            .unwrap();
        append_message(pool, conv, "assistant", &serde_json::json!("reply"), None).await.unwrap();
    }
    conv.0
}

#[tokio::test]
async fn erasable_conversation_ids_covers_the_principals_direct_conversations_only() {
    let (pool, _g) = db().await;
    insert_channel(&pool, "c1").await;
    insert_channel(&pool, "c2").await;
    let alice = user_with_identity(&pool, "alice", "c1", "alice-n").await;
    // A second identity of alice's on another instance.
    sqlx::query("INSERT INTO identity (provider, subject, user_id) VALUES ('channel:c2', 'alice-n2', $1)")
        .bind(alice)
        .execute(&pool)
        .await
        .unwrap();
    let _bob = user_with_identity(&pool, "bob", "c1", "bob-n").await;

    let only_alice = conv_with_senders(&pool, "c1", "d-alice", Some(1), &[Some("alice-n"), Some("alice-n")]).await;
    let on_c2 = conv_with_senders(&pool, "c2", "d-alice-c2", Some(1), &[Some("alice-n2")]).await;
    let shared_direct = conv_with_senders(&pool, "c1", "d-both", Some(1), &[Some("alice-n"), Some("bob-n")]).await;
    let stranger_direct = conv_with_senders(&pool, "c1", "d-stranger", Some(1), &[Some("alice-n"), Some("nobody-n")]).await;
    let group = conv_with_senders(&pool, "c1", "g1", Some(2), &[Some("alice-n")]).await;
    let unknown_kind = conv_with_senders(&pool, "c1", "u1", None, &[Some("alice-n")]).await;
    let bobs = conv_with_senders(&pool, "c1", "d-bob", Some(1), &[Some("bob-n")]).await;
    // Later seen as a group: kind 2 for good, so it is excluded even though only alice spoke.
    let flipped = conv_with_senders(&pool, "c1", "flip", Some(1), &[Some("alice-n")]).await;
    kubeclaw_store::conversation::record_kind(&pool, kubeclaw_store::conversation::ConversationId(flipped), 2)
        .await
        .unwrap();
    // The identity of the same subject on another instance does not count: alice-n on c2 is nobody's.
    let wrong_instance = conv_with_senders(&pool, "c2", "d-wrong", Some(1), &[Some("alice-n")]).await;
    // Owned (oidc) conversations stay included, even with another sender.
    let owned = conv_with_senders(&pool, "c1", "owned", None, &[Some("bob-n")]).await;
    sqlx::query("UPDATE conversation SET owner_principal = $1 WHERE id = $2")
        .bind(alice)
        .bind(owned)
        .execute(&pool)
        .await
        .unwrap();
    // Messages without a sender (scheduled or task results) neither qualify nor disqualify.
    let with_system = conv_with_senders(&pool, "c1", "d-sys", Some(1), &[Some("alice-n"), None, Some("")]).await;
    let only_system = conv_with_senders(&pool, "c1", "d-onlysys", Some(1), &[None]).await;

    let ids = kubeclaw_store::conversation::erasable_conversation_ids(&pool, alice, None).await.unwrap();
    let got: std::collections::HashSet<Uuid> = ids.iter().copied().collect();
    let want: std::collections::HashSet<Uuid> = [only_alice, on_c2, owned, with_system].into_iter().collect();
    assert_eq!(got, want, "ids={ids:?}");
    for (name, c) in [
        ("shared direct", shared_direct),
        ("stranger direct", stranger_direct),
        ("group", group),
        ("unknown kind", unknown_kind),
        ("bob's", bobs),
        ("flipped to group", flipped),
        ("wrong instance", wrong_instance),
        ("no sender", only_system),
    ] {
        assert!(!got.contains(&c), "{name} must not be erased");
    }

    // The conversation a self-erase request was made in is added when it is not a group and nobody else spoke in it.
    let ids = kubeclaw_store::conversation::erasable_conversation_ids(&pool, alice, Some(("c1", "d-onlysys"))).await.unwrap();
    assert!(ids.contains(&only_system));
    for (r, c) in [("g1", group), ("d-both", shared_direct), ("flip", flipped)] {
        let ids = kubeclaw_store::conversation::erasable_conversation_ids(&pool, alice, Some(("c1", r))).await.unwrap();
        assert!(!ids.contains(&c), "{r}: a group or a shared conversation is not added by the request");
    }
}

#[tokio::test]
async fn still_erasable_follows_the_same_rule_and_the_sender_index_exists() {
    let (pool, _g) = db().await;
    insert_channel(&pool, "c1").await;
    let alice = user_with_identity(&pool, "alice", "c1", "alice-n").await;
    let conv = conv_with_senders(&pool, "c1", "d-alice", Some(1), &[Some("alice-n")]).await;
    assert!(kubeclaw_store::conversation::still_erasable(&pool, alice, conv, None).await.unwrap());
    // Another sender speaks after the list was computed: no longer erasable.
    kubeclaw_store::conversation::append_message_from(
        &pool,
        kubeclaw_store::conversation::ConversationId(conv),
        "user",
        &serde_json::json!("hi"),
        None,
        Some("bob-n"),
    )
    .await
    .unwrap();
    assert!(!kubeclaw_store::conversation::still_erasable(&pool, alice, conv, None).await.unwrap());
    // A flip to group also drops it.
    let conv2 = conv_with_senders(&pool, "c1", "d2", Some(1), &[Some("alice-n")]).await;
    assert!(kubeclaw_store::conversation::still_erasable(&pool, alice, conv2, None).await.unwrap());
    kubeclaw_store::conversation::record_kind(&pool, kubeclaw_store::conversation::ConversationId(conv2), 2).await.unwrap();
    assert!(!kubeclaw_store::conversation::still_erasable(&pool, alice, conv2, None).await.unwrap());
    // Migration 0095's index is present.
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM pg_indexes WHERE indexname = 'message_user_sender_idx'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n, 1);
}

/// docs/specs/2026-12-02-v2-governance-docs-tests.md 2: a conversation erase sets the rationale to NULL on the approval rows keyed by its
/// ref and on the audit rows reachable by its run ids or its approval turn ids; a policy-path row (no turn id, no run id) is KEPT (the
/// documented limit), and so are another conversation's rows. The count and the audit reason carry it.
#[tokio::test]
async fn conversation_erase_scrubs_approval_and_run_and_turn_keyed_rationale_and_keeps_policy_rows() {
    let (pool, _g) = db().await;
    insert_channel(&pool, "c1").await;
    let user = insert_user(&pool, "u1").await;
    let doomed = load_or_create_conversation(&pool, "c1", "doomed").await.unwrap().0;
    let other = load_or_create_conversation(&pool, "c1", "other").await.unwrap().0;
    let run_of = |conv: Uuid, parent: &'static str| {
        let pool = pool.clone();
        async move {
            let id = Uuid::new_v4();
            sqlx::query(
                "INSERT INTO agent_run (id, profile, mode, principal, conversation_id, channel_instance_id, conversation_ref, \
                    parent_turn_id, parent_tool_use_id, status, profile_snapshot, effective_tools, task_text) \
                 VALUES ($1, 'general', 'foreground', $2, $3, 'c1', 'room', $4, 'u', 'completed', '{}', '[]', '')",
            )
            .bind(id).bind(user).bind(conv).bind(parent)
            .execute(&pool).await.unwrap();
            id
        }
    };
    let doomed_run = run_of(doomed, "p1").await;
    let other_run = run_of(other, "p2").await;
    let audit = |resource: &'static str, turn: Option<&'static str>, run: Option<Uuid>, rationale: &'static str| {
        let pool = pool.clone();
        async move {
            sqlx::query(
                "INSERT INTO authz_audit (principal, verb, resource, verdict, reason, turn_id, agent_run_id, rationale, created_at) \
                 VALUES ($1, 'invoke', $2, 'allow', 'r', $3, $4, $5, now())",
            )
            .bind(user).bind(resource).bind(turn).bind(run).bind(rationale)
            .execute(&pool).await.unwrap();
        }
    };
    audit("run:doomed", None, Some(doomed_run), "subagent row").await;
    audit("approval:doomed", Some("turn-doomed"), None, "approval row").await;
    audit("policy:doomed", None, None, "policy-path row").await;
    audit("run:other", None, Some(other_run), "other run").await;
    audit("approval:other", Some("turn-other"), None, "other approval").await;
    let approval = |turn: &'static str, conv_ref: &'static str, rationale: Option<&'static str>| {
        let pool = pool.clone();
        async move {
            sqlx::query(
                "INSERT INTO approval_request (id, principal, turn_id, channel_instance, conversation_ref, tool, source, reasons, arguments_sha256, \
                     state, expires_at, decided_at, rationale, owner_subject) \
                 VALUES (gen_random_uuid(), $1, $2, 'c1', $3, 'tool', '{}'::jsonb, '[]'::jsonb, 'x', 'approved', now() + interval '1 hour', now(), $4, 'phone-' || $3)",
            )
            .bind(user).bind(turn).bind(conv_ref).bind(rationale)
            .execute(&pool).await.unwrap();
        }
    };
    approval("turn-doomed", "doomed", Some("asked about user")).await;
    approval("turn-doomed-2", "doomed", None).await;
    approval("turn-other", "other", Some("other conv")).await;
    // A pending, non-parked request of the conversation is a live request: it keeps its real ref.
    sqlx::query(
        "INSERT INTO approval_request (id, principal, turn_id, channel_instance, conversation_ref, tool, source, reasons, arguments_sha256, state, expires_at, owner_subject) \
         VALUES (gen_random_uuid(), $1, 'turn-pending', 'c1', 'doomed', 'tool', '{}'::jsonb, '[]'::jsonb, 'x', 'pending', now() + interval '1 hour', 'phone-doomed')",
    )
    .bind(user)
    .execute(&pool)
    .await
    .unwrap();
    let kept = |sql: &'static str| {
        let pool = pool.clone();
        async move { count(&pool, sql).await }
    };

    let c = erase(&pool, "c1", "doomed").await.unwrap().expect("erased");
    assert_eq!(c.rationale_scrubbed, 3, "one approval row, the run-keyed and the approval-turn-keyed audit rows");
    assert_eq!(
        kept("SELECT count(*) FROM approval_request WHERE conversation_ref LIKE 'erased:%' AND state <> 'pending' AND channel_instance = 'c1'").await,
        2,
        "the decided rows of the erased conversation carry the placeholder, not the person's ref"
    );
    assert_eq!(kept("SELECT count(*) FROM approval_request WHERE conversation_ref = 'doomed' AND state <> 'pending'").await, 0);
    assert_eq!(kept("SELECT count(*) FROM approval_request WHERE conversation_ref = 'doomed' AND state = 'pending'").await, 1);
    assert_eq!(kept("SELECT count(*) FROM approval_request WHERE conversation_ref = 'doomed' AND rationale IS NOT NULL").await, 0);
    // The anonymous owner's channel-native id goes with the decided rows; the live pending row keeps it (a decision needs it).
    assert_eq!(kept("SELECT count(*) FROM approval_request WHERE conversation_ref LIKE 'erased:%' AND owner_subject IS NOT NULL").await, 0);
    assert_eq!(kept("SELECT count(*) FROM approval_request WHERE conversation_ref = 'doomed' AND state = 'pending' AND owner_subject = 'phone-doomed'").await, 1);
    assert_eq!(kept("SELECT count(*) FROM approval_request WHERE conversation_ref = 'other' AND owner_subject = 'phone-other'").await, 1);
    assert_eq!(kept("SELECT count(*) FROM authz_audit WHERE resource IN ('run:doomed', 'approval:doomed') AND rationale IS NOT NULL").await, 0);
    assert_eq!(
        kept("SELECT count(*) FROM authz_audit WHERE resource IN ('run:doomed', 'approval:doomed')").await,
        2,
        "the audit facts stay"
    );
    assert_eq!(
        kept("SELECT count(*) FROM authz_audit WHERE resource = 'policy:doomed' AND rationale = 'policy-path row'").await,
        1,
        "a policy-path row carries neither run nor turn id: kept until a principal erase or audit retention"
    );
    assert_eq!(kept("SELECT count(*) FROM approval_request WHERE conversation_ref = 'other' AND rationale IS NOT NULL").await, 1);
    assert_eq!(kept("SELECT count(*) FROM authz_audit WHERE resource IN ('run:other', 'approval:other') AND rationale IS NOT NULL").await, 2);
    let reason: String = sqlx::query_scalar("SELECT reason FROM authz_audit WHERE resource = $1")
        .bind(format!("conversation:{doomed}")).fetch_one(&pool).await.unwrap();
    assert!(reason.ends_with("rationale_scrubbed=3"), "{reason}");
    // Re-run: the conversation is gone, nothing is counted or written.
    let before = kept("SELECT count(*) FROM authz_audit").await;
    assert!(erase(&pool, "c1", "doomed").await.unwrap().is_none());
    assert_eq!(kept("SELECT count(*) FROM authz_audit").await, before);
}

/// With no run and no approval row the audit statement is skipped and nothing is counted.
#[tokio::test]
async fn conversation_erase_without_runs_or_approvals_scrubs_nothing() {
    let (pool, _g) = db().await;
    insert_channel(&pool, "c1").await;
    let user = insert_user(&pool, "u1").await;
    load_or_create_conversation(&pool, "c1", "room").await.unwrap();
    sqlx::query("INSERT INTO authz_audit (principal, verb, resource, verdict, reason, rationale, created_at) VALUES ($1, 'invoke', 'tool:t', 'allow', 'r', 'kept', now())")
        .bind(user).execute(&pool).await.unwrap();
    let c = erase(&pool, "c1", "room").await.unwrap().expect("erased");
    assert_eq!(c.rationale_scrubbed, 0);
    assert_eq!(count(&pool, "SELECT count(*) FROM authz_audit WHERE rationale = 'kept'").await, 1);
}

/// L7: an API or subagent run's approval can carry a conversation_ref other than the conversation's; it is reached by `agent_run_id`, and
/// its turn id leads to the audit row. A row reached by both the run id and the turn id is counted once (the two audit UPDATEs are split
/// per key, the second only sees rows still carrying a rationale). Migration 0097's partial indexes exist.
#[tokio::test]
async fn conversation_erase_scrubs_a_run_approval_with_another_ref_and_counts_a_doubly_keyed_audit_row_once() {
    let (pool, _g) = db().await;
    insert_channel(&pool, "c1").await;
    let user = insert_user(&pool, "u1").await;
    let doomed = load_or_create_conversation(&pool, "c1", "doomed").await.unwrap().0;
    let run = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO agent_run (id, profile, mode, principal, conversation_id, channel_instance_id, conversation_ref, \
            parent_turn_id, parent_tool_use_id, status, profile_snapshot, effective_tools, task_text) \
         VALUES ($1, 'general', 'background', $2, $3, 'c1', 'api-synthetic-ref', 'p1', 'u', 'completed', '{}', '[]', '')",
    )
    .bind(run).bind(user).bind(doomed)
    .execute(&pool).await.unwrap();
    sqlx::query(
        "INSERT INTO approval_request (id, principal, turn_id, channel_instance, conversation_ref, tool, source, reasons, arguments_sha256, \
             state, expires_at, decided_at, rationale, agent_run_id) \
         VALUES (gen_random_uuid(), $1, 'turn-api', 'c1', 'api-synthetic-ref', 'tool', '{}'::jsonb, '[]'::jsonb, 'x', 'approved', \
                 now() + interval '1 hour', now(), 'api run approval', $2)",
    )
    .bind(user).bind(run)
    .execute(&pool).await.unwrap();
    for (resource, turn, run_id) in [("approval:api", Some("turn-api"), None), ("both:keys", Some("turn-api"), Some(run)), ("run:only", None, Some(run))] {
        sqlx::query(
            "INSERT INTO authz_audit (principal, verb, resource, verdict, reason, turn_id, agent_run_id, rationale, created_at) \
             VALUES ($1, 'invoke', $2, 'allow', 'r', $3, $4, 'model text', now())",
        )
        .bind(user).bind(resource).bind(turn).bind(run_id)
        .execute(&pool).await.unwrap();
    }
    let c = erase(&pool, "c1", "doomed").await.unwrap().expect("erased");
    assert_eq!(c.rationale_scrubbed, 4, "the approval row (by run id) plus three audit rows, the doubly keyed one once");
    assert_eq!(count(&pool, "SELECT count(*) FROM approval_request WHERE rationale IS NOT NULL").await, 0);
    assert_eq!(count(&pool, "SELECT count(*) FROM authz_audit WHERE rationale IS NOT NULL").await, 0);
    let reason: String = sqlx::query_scalar("SELECT reason FROM authz_audit WHERE resource = $1")
        .bind(format!("conversation:{doomed}")).fetch_one(&pool).await.unwrap();
    assert!(reason.ends_with("rationale_scrubbed=4"), "{reason}");
    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM pg_indexes WHERE indexname IN \
             ('authz_audit_rationale_run_idx', 'authz_audit_rationale_turn_idx', 'approval_request_rationale_conv_idx')"
        )
        .await,
        3
    );
}

#[tokio::test]
async fn a_conversation_with_a_marker_row_is_not_erasable_by_the_principal() {
    use kubeclaw_store::conversation::{append_user_row, erasable_conversation_ids, still_erasable, NewUserRow};
    let (pool, _g) = db().await;
    insert_channel(&pool, "c1").await;
    let alice = user_with_identity(&pool, "alice", "c1", "alice-n").await;
    let content = serde_json::json!("hi");
    let marker_row = |conv, flag| NewUserRow {
        conversation: conv,
        instance: "c1",
        conversation_ref: "",
        content: &content,
        attachment_shas: &[],
        native_identity: None,
        anonymous_inbound: flag,
        sender_principal: Some(ANONYMOUS_PRINCIPAL),
        native_message_id: None,
        retained: &[],
    };
    let control = conv_with_senders(&pool, "c1", "d-control", Some(1), &[Some("alice-n")]).await;
    let marked = conv_with_senders(&pool, "c1", "d-marked", Some(1), &[Some("alice-n")]).await;
    append_user_row(&pool, marker_row(kubeclaw_store::conversation::ConversationId(marked), true)).await.unwrap();
    let owned = conv_with_senders(&pool, "c1", "d-owned", None, &[Some("alice-n")]).await;
    append_user_row(&pool, marker_row(kubeclaw_store::conversation::ConversationId(owned), true)).await.unwrap();
    sqlx::query("UPDATE conversation SET owner_principal = $1 WHERE id = $2")
        .bind(alice)
        .bind(owned)
        .execute(&pool)
        .await
        .unwrap();
    let marker_count = count(&pool, "SELECT count(*) FROM message WHERE native_identity = E'\\x01anonymous'").await;
    assert_eq!(marker_count, 2);

    let ids = erasable_conversation_ids(&pool, alice, None).await.unwrap();
    assert!(ids.contains(&control), "control without a marker row is listed");
    assert!(!ids.contains(&marked), "a marker row is another sender");
    assert!(ids.contains(&owned), "an owned conversation is listed with a marker row");
    assert!(still_erasable(&pool, alice, control, None).await.unwrap());
    assert!(!still_erasable(&pool, alice, marked, None).await.unwrap());
}

#[tokio::test]
async fn conversation_erase_removes_only_grants_to_that_conversation() {
    let (pool, _c) = db().await;
    insert_channel(&pool, "chan-a").await;
    conv_with_attachment(&pool, "chan-a", REF, b"x").await;
    let user = kubeclaw_test_support::fixtures::insert_user(&pool, "alice", None, "active").await;
    let bob = kubeclaw_test_support::fixtures::insert_user(&pool, "bob", None, "active").await;
    let g = kubeclaw_store::notice_grant::grant;
    g(&pool, user, "echo", "chan-a", REF).await.unwrap();
    g(&pool, bob, "echo", "chan-a", REF).await.unwrap();
    g(&pool, user, "scan", "chan-a", "elsewhere").await.unwrap();
    g(&pool, user, "other", "chan-b", REF).await.unwrap();
    let counts = erase(&pool, "chan-a", REF).await.unwrap().unwrap();
    assert_eq!(counts.notice_grants, 2);
    let mut left: Vec<(Uuid, String)> =
        sqlx::query_as("SELECT principal, capability FROM notice_grant")
            .fetch_all(&pool)
            .await
            .unwrap();
    left.sort_by(|a, b| a.1.cmp(&b.1));
    assert_eq!(
        left,
        [(user, "other".to_string()), (user, "scan".to_string())],
        "the same user's grants to other conversations stay"
    );
    let again = erase(&pool, "chan-a", REF).await.unwrap();
    assert!(again.is_none_or(|c| c.notice_grants == 0), "idempotent");
}

/// docs/specs/2026-12-30-v2-run-file-export.md 8.10: the conversation's exports go to `erasing` in the erase transaction.
#[tokio::test]
async fn the_erase_marks_exports_in_its_transaction() {
    let (pool, _g) = db().await;
    insert_channel(&pool, "c1").await;
    let admin: Uuid = sqlx::query_scalar(r#"INSERT INTO "user" (username, status) VALUES ('adm','active') RETURNING id"#)
        .fetch_one(&pool)
        .await
        .unwrap();
    let (conv, _sha) = conv_with_attachment(&pool, "c1", REF, b"bytes").await;
    let (other, _) = conv_with_attachment(&pool, "c1", "other-room", b"more").await;
    for (c, key) in [(conv, "k/mine"), (other, "k/other")] {
        sqlx::query(
            "INSERT INTO run_export (id, anchor_turn, principal, conversation_id, sandbox, path, size, object_key, state) \
             VALUES (gen_random_uuid(), 'turn-1', $1, $2, 'box', 'secret-name.txt', 3, $3, 'uploading')",
        )
        .bind(admin)
        .bind(c)
        .bind(key)
        .execute(&pool)
        .await
        .unwrap();
    }
    kubeclaw_store::conversation::erase_by_id(&pool, conv, PrincipalId(admin)).await.unwrap().expect("found");
    let rows: Vec<(String, String, String)> = sqlx::query_as("SELECT object_key, state, path FROM run_export ORDER BY object_key")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(
        rows,
        [
            ("k/mine".to_string(), "erasing".to_string(), "[erased]".to_string()),
            ("k/other".to_string(), "uploading".to_string(), "secret-name.txt".to_string()),
        ]
    );
}
