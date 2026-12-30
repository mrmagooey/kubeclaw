//! #52: `principal_erase::erase_principal_rows` (spec S1.4 steps 4, 5, 7, 8, 9).

use kubeclaw_store::conversation::{append_message_from, claim_or_load, Claimed};
use kubeclaw_store::principal_erase::{
    erase_principal_rows, PrincipalEraseCounts, PrincipalEraseError,
};
use kubeclaw_store::schedule::{create_schedule, Trigger};
use kubeclaw_store::task::{self, CreateOutcome, NewTask};
use kubeclaw_store::{PrincipalId, ANONYMOUS_PRINCIPAL};
use kubeclaw_test_support::fixtures::{add_member, grant_role_verb, insert_channel, insert_user};
use sqlx::PgPool;
use uuid::Uuid;

/// A schedule, a running and a completed task, an api key, a link code, a quota bucket, a group membership, a user
/// role binding and (when `identity_subject` is set) a channel identity for `u`.
async fn populate(pool: &PgPool, u: Uuid, conv: Uuid, tag: &str, identity_subject: Option<&str>) {
    create_schedule(
        pool,
        PrincipalId(u),
        "c1",
        "room",
        "remind me about the secret",
        Trigger::Cron("0 0 9 * * *".into()),
    )
    .await
    .unwrap();
    for (ext, complete) in [("run-1", false), ("done-1", true)] {
        let ext = format!("{tag}-{ext}");
        let nt = NewTask {
            scope_from: None,
            budget: None,
            max_running_per_principal: kubeclaw_store::task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
            chain_depth: 0,
            source: "capability",
            id: None,
            global_cap: None,
            capability: "echo",
            external_id: &ext,
            principal: PrincipalId(u),
            channel_instance: "c1",
            conversation_ref: "room",
            conversation_id: conv,
            origin_turn_id: "turn-1",
            description: "scan example.org",
            deadline_seconds: 3600,
            refuse: None,
            origin_tool: None,
            parent: None,
        };
        assert!(matches!(
            task::create_task(pool, &nt).await.unwrap(),
            CreateOutcome::Created(_)
        ));
        if complete {
            task::complete_task(
                pool,
                "capability",
                "echo",
                &ext,
                &serde_json::json!("result text"),
                false,
                task::ResultFiltered::None,
            )
            .await
            .unwrap();
        }
    }
    sqlx::query(
        "INSERT INTO admin_api_key (user_id, name, key_hash, prefix) VALUES ($1, 'k', $2, 'p')",
    )
    .bind(u)
    .bind(format!("hash-{tag}"))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO link_code (instance_id, target_native_identity, requester_user_id, requested_via, code_hash, expires_at) VALUES ('c1', 'x', $1, 'admin', $2, now() + interval '1 hour')")
        .bind(u).bind(tag.as_bytes()).execute(pool).await.unwrap();
    sqlx::query("INSERT INTO quota_bucket (principal, kind, tokens, capacity, refill_per_second) VALUES ($1, 'llm_turn', 1, 1, 1)")
        .bind(u).execute(pool).await.unwrap();
    add_member(pool, u, &format!("g-{tag}"), "manual").await;
    grant_role_verb(pool, "user", &u.to_string(), "invoke", "tool:echo").await;
    if let Some(sub) = identity_subject {
        sqlx::query(
            "INSERT INTO identity (provider, subject, user_id) VALUES ('channel:c1', $1, $2)",
        )
        .bind(sub)
        .bind(u)
        .execute(pool)
        .await
        .unwrap();
    }
}

/// Returns (pool, guard, victim [disabled], bystander, shared conversation).
async fn populated() -> (PgPool, kubeclaw_test_support::Guard, Uuid, Uuid, Uuid) {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "c1", "none").await;
    let victim = insert_user(&pool, "victim", Some("v@example.org"), "active").await;
    sqlx::query(r#"UPDATE "user" SET password_hash = 'x' WHERE id = $1"#)
        .bind(victim)
        .execute(&pool)
        .await
        .unwrap();
    let bystander = insert_user(&pool, "bystander", None, "active").await;
    let Claimed::Owned(row) = claim_or_load(&pool, "c1", "room", victim, false)
        .await
        .unwrap()
    else {
        panic!("shared room")
    };
    let shared = row.id.0;
    populate(&pool, victim, shared, "v", Some("U9")).await;
    populate(&pool, bystander, shared, "b", Some("U8")).await;
    // the shared-room message of the victim, and one of the bystander
    append_message_from(
        &pool,
        row.id,
        "user",
        &serde_json::json!("hi"),
        None,
        Some("U9"),
    )
    .await
    .unwrap();
    append_message_from(
        &pool,
        row.id,
        "user",
        &serde_json::json!("yo"),
        None,
        Some("U8"),
    )
    .await
    .unwrap();
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(victim)
        .execute(&pool)
        .await
        .unwrap();
    (pool, g, victim, bystander, shared)
}

#[tokio::test]
async fn erase_principal_rows_removes_the_erased_list_keeps_the_retained_list_and_scrubs_labels() {
    let (pool, _g, victim, bystander, shared_conv) = populated().await;
    let c = erase_principal_rows(&pool, victim, PrincipalId(bystander), "admin")
        .await
        .unwrap();
    assert_eq!(c.schedules_removed, 1);
    assert_eq!(c.tasks_cancelled, 1);
    assert_eq!(c.tasks_scrubbed, 2);
    assert_eq!(c.native_identity_scrubbed, 1);
    assert_eq!(
        (
            c.role_bindings_removed,
            c.api_keys_removed,
            c.link_codes_removed,
            c.quota_buckets_removed,
            c.group_memberships_removed
        ),
        (1, 1, 1, 1, 1)
    );
    for (sql, want) in [
        ("SELECT count(*) FROM schedule WHERE principal = $1", 0),
        ("SELECT count(*) FROM admin_api_key WHERE user_id = $1", 0),
        ("SELECT count(*) FROM link_code WHERE requester_user_id = $1", 0),
        ("SELECT count(*) FROM quota_bucket WHERE principal = $1", 0),
        ("SELECT count(*) FROM group_member WHERE user_id = $1", 0),
        ("SELECT count(*) FROM role_binding WHERE subject_kind = 'user' AND subject_id = $1::text", 0),
        // retained by design:
        ("SELECT count(*) FROM identity WHERE user_id = $1", 1),
        ("SELECT count(*) FROM task WHERE principal = $1", 2),
    ] {
        let n: i64 = sqlx::query_scalar(sql).bind(victim).fetch_one(&pool).await.unwrap();
        assert_eq!(n, want, "{sql}");
    }
    // task shells: content scrubbed, rows kept, the running one cancelled by the system reason
    let tasks: Vec<(String, String, Option<String>, String, Option<String>)> = sqlx::query_as(
        "SELECT description, status, cancelled_by, conversation_ref, result_preview FROM task WHERE principal = $1 ORDER BY created_at",
    ).bind(victim).fetch_all(&pool).await.unwrap();
    assert!(tasks
        .iter()
        .all(|t| t.0 == "[erased]" && t.3 == "erased:principal"));
    assert!(tasks
        .iter()
        .any(|t| t.2.as_deref() == Some("system:principal_erased") && t.1 == "cancelled"));
    assert!(tasks
        .iter()
        .any(|t| t.1 == "completed" && t.4.as_deref() == Some("[erased]")));
    // the victim's shared-room message stays, its identity is replaced by the fixed erased marker; the bystander's label is intact
    let msgs: Vec<Option<String>> = sqlx::query_scalar(
        "SELECT native_identity FROM message WHERE conversation_id = $1 ORDER BY id",
    )
    .bind(shared_conv)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        msgs,
        vec![
            Some(kubeclaw_store::ERASED_NATIVE_IDENTITY.to_string()),
            Some("U8".to_string())
        ]
    );
    // a re-run changes nothing
    erase_principal_rows(&pool, victim, PrincipalId(bystander), "admin")
        .await
        .unwrap();
    let again: Vec<Option<String>> = sqlx::query_scalar(
        "SELECT native_identity FROM message WHERE conversation_id = $1 ORDER BY id",
    )
    .bind(shared_conv)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(again, msgs);
    // tombstone
    let (status, email, pw): (String, Option<String>, Option<String>) =
        sqlx::query_as(r#"SELECT status, email, password_hash FROM "user" WHERE id = $1"#)
            .bind(victim)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!((status.as_str(), email, pw), ("disabled", None, None));
    // bystander untouched
    for sql in [
        "SELECT count(*) FROM schedule WHERE principal = $1",
        "SELECT count(*) FROM admin_api_key WHERE user_id = $1",
        "SELECT count(*) FROM quota_bucket WHERE principal = $1",
        "SELECT count(*) FROM group_member WHERE user_id = $1",
    ] {
        let n: i64 = sqlx::query_scalar(sql)
            .bind(bystander)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(n, 1, "{sql}");
    }
    let (d, st): (String, String) = sqlx::query_as(
        "SELECT description, status FROM task WHERE principal = $1 AND status = 'running'",
    )
    .bind(bystander)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((d.as_str(), st.as_str()), ("scan example.org", "running"));
    // one audit row, UUID only, actor recorded
    let (principal, reason): (Option<Uuid>, String) =
        sqlx::query_as("SELECT principal, reason FROM authz_audit WHERE resource = $1")
            .bind(format!("user:{victim}"))
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(principal, Some(bystander));
    assert!(reason.contains("schedules_removed=1"));
    assert!(!reason.contains("victim") && !reason.contains("example.org"));
}

#[tokio::test]
async fn erase_keeps_a_disabled_tombstone_and_is_idempotent() {
    let (pool, _g, victim, bystander, _c) = populated().await;
    erase_principal_rows(&pool, victim, PrincipalId(bystander), "admin")
        .await
        .unwrap();
    let again = erase_principal_rows(&pool, victim, PrincipalId(bystander), "admin")
        .await
        .unwrap();
    assert_eq!(
        again,
        PrincipalEraseCounts::default(),
        "a re-run finds nothing left"
    );
    let audits: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource = $1")
        .bind(format!("user:{victim}"))
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(audits, 1, "a no-op re-run writes no second audit row");
    assert!(matches!(
        erase_principal_rows(&pool, bystander, PrincipalId(victim), "admin").await,
        Err(PrincipalEraseError::NotDisabled)
    ));
    assert!(matches!(
        erase_principal_rows(&pool, Uuid::new_v4(), PrincipalId(victim), "admin").await,
        Err(PrincipalEraseError::NotFound)
    ));
    assert!(matches!(
        erase_principal_rows(&pool, ANONYMOUS_PRINCIPAL, PrincipalId(victim), "admin").await,
        Err(PrincipalEraseError::Protected)
    ));
    // a service principal is protected even when disabled
    let svc: Uuid = sqlx::query_scalar(r#"INSERT INTO "user" (username, status, kind) VALUES ('svc:x', 'disabled', 'service') RETURNING id"#)
        .fetch_one(&pool).await.unwrap();
    assert!(matches!(
        erase_principal_rows(&pool, svc, PrincipalId(victim), "admin").await,
        Err(PrincipalEraseError::Protected)
    ));
}

#[tokio::test]
async fn principal_erase_nulls_the_note_and_counts_a_row_whose_only_content_is_the_note() {
    let (pool, _g, victim, bystander, _shared) = populated().await;
    let id: uuid::Uuid = sqlx::query_scalar("SELECT id FROM task WHERE principal = $1 ORDER BY created_at LIMIT 1")
        .bind(victim)
        .fetch_one(&pool)
        .await
        .unwrap();
    let put_note = |note: &'static str| {
        let pool = pool.clone();
        async move {
            sqlx::query("UPDATE task SET progress_note = $2, progress_at = now() WHERE id = $1")
                .bind(id)
                .bind(note)
                .execute(&pool)
                .await
                .unwrap();
        }
    };
    put_note("indexing 3 of 12").await;
    erase_principal_rows(&pool, victim, PrincipalId(bystander), "admin").await.unwrap();
    let (note, kept_time): (Option<String>, bool) =
        sqlx::query_as("SELECT progress_note, progress_at IS NOT NULL FROM task WHERE id = $1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!((note, kept_time), (None, true), "the note is erased, the timestamp kept");
    // The row is already scrubbed; a note written afterwards is its ONLY remaining content and must still be counted.
    put_note("late note").await;
    let c = erase_principal_rows(&pool, victim, PrincipalId(bystander), "admin").await.unwrap();
    assert_eq!(c.tasks_scrubbed, 1);
}

/// R11: a pending user is not erasable until rejected (disabled); the erase path requires `disabled`.
#[tokio::test]
async fn a_pending_user_cannot_be_erased_until_rejected() {
    let (pool, _g, _victim, bystander, _c) = populated().await;
    let pending = insert_user(&pool, "pending-victim", None, "pending").await;
    let err = erase_principal_rows(&pool, pending, PrincipalId(bystander), "admin")
        .await
        .expect_err("a pending user must be rejected before erase");
    assert!(matches!(err, PrincipalEraseError::NotDisabled));
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(pending)
        .execute(&pool)
        .await
        .unwrap();
    erase_principal_rows(&pool, pending, PrincipalId(bystander), "admin")
        .await
        .expect("control: once rejected (disabled) the same call succeeds");
}

use kubeclaw_store::conversation::ConversationId;
use kubeclaw_store::task_group::{self, JoinOutcome};

#[tokio::test]
async fn principal_erase_deletes_task_group_where_principal_and_spares_another_principals_group() {
    let (pool, _g, victim, bystander, shared) = populated().await;
    let mut groups = Vec::new();
    for (who, tag) in [(victim, "v"), (bystander, "b")] {
        let ids: Vec<task::TaskId> = sqlx::query_scalar::<_, Uuid>(
            "SELECT id FROM task WHERE external_id = ANY($1) ORDER BY external_id",
        )
        .bind(vec![format!("{tag}-run-1"), format!("{tag}-done-1")])
        .fetch_all(&pool)
        .await
        .unwrap()
        .into_iter()
        .map(task::TaskId)
        .collect();
        assert_eq!(ids.len(), 2);
        let out = task_group::join_group(&pool, PrincipalId(who), "c1", "room", ConversationId(shared), &ids, 3600).await.unwrap();
        let JoinOutcome::Joined { group } = out else { panic!("{out:?}") };
        groups.push(group);
    }
    let c = erase_principal_rows(&pool, victim, PrincipalId(bystander), "admin").await.unwrap();
    assert_eq!(c.task_groups_removed, 1);
    let left: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM task_group ORDER BY id").fetch_all(&pool).await.unwrap();
    assert_eq!(left, vec![groups[1]], "the bystander's group survives, the victim's is gone");
    let again = erase_principal_rows(&pool, victim, PrincipalId(bystander), "admin").await.unwrap();
    assert_eq!(again.task_groups_removed, 0, "idempotent");
}

/// Principal erasure never deletes conversations and `pending_retraction` holds no principal data, so it leaves the table alone.
/// An INVARIANT PIN: green before this task by design (nothing in principal erasure touches the table). It turns RED under the
/// plausible wrong implementation "clean pending rows while erasing" (mutation 2 in Step 6 adds a blanket DELETE to
/// `erase_principal_rows`).
#[tokio::test]
async fn principal_erase_leaves_pending_retraction_alone() {
    let (pool, _g, victim, bystander, _shared) = populated().await;
    sqlx::query("INSERT INTO pending_retraction (channel_instance_id, conversation_ref, native_message_id) VALUES ('c1', 'room', 'n-1')")
        .execute(&pool)
        .await
        .unwrap();
    erase_principal_rows(&pool, victim, PrincipalId(bystander), "admin").await.unwrap();
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM pending_retraction").fetch_one(&pool).await.unwrap();
    assert_eq!(n, 1);
}

/// docs/specs/2026-11-21-v2-subagents.md 4.7: erasure deletes the principal's agent runs (and only theirs); the audit
/// lineage column is not a foreign key, so the audit rows stay.
#[tokio::test]
async fn erasure_deletes_agent_runs() {
    let (pool, _g, victim, bystander, shared) = populated().await;
    for who in [victim, bystander] {
        for _ in 0..2 {
            sqlx::query(
                "INSERT INTO agent_run (id, profile, mode, principal, conversation_id, channel_instance_id, conversation_ref, \
                    parent_turn_id, parent_tool_use_id, profile_snapshot, task_text, result_preview) \
                 VALUES (gen_random_uuid(), 'general', 'foreground', $1, $2, 'c1', 'room', 't', 'u', '{}', 'secret task', 'secret result')",
            )
            .bind(who)
            .bind(shared)
            .execute(&pool)
            .await
            .unwrap();
        }
    }
    let c = erase_principal_rows(&pool, victim, PrincipalId(bystander), "admin").await.unwrap();
    assert_eq!(c.agent_runs_removed, 2);
    let n = |who: Uuid| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM agent_run WHERE principal = $1")
                .bind(who)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    assert_eq!((n(victim).await, n(bystander).await), (0, 2));
    let again = erase_principal_rows(&pool, victim, PrincipalId(bystander), "admin").await.unwrap();
    assert_eq!(again.agent_runs_removed, 0, "idempotent");
}

/// docs/specs/2026-11-24-v2-agent-run-transcripts.md T2: the transcript follows its run when the principal is erased.
#[tokio::test]
async fn erasure_deletes_agent_run_transcripts() {
    let (pool, _g, victim, bystander, shared) = populated().await;
    let mut runs = vec![];
    for who in [victim, bystander] {
        let id: Uuid = sqlx::query_scalar(
            "INSERT INTO agent_run (id, profile, mode, principal, conversation_id, channel_instance_id, conversation_ref, \
                parent_turn_id, parent_tool_use_id, profile_snapshot, task_text) \
             VALUES (gen_random_uuid(), 'general', 'foreground', $1, $2, 'c1', 'room', 't', 'u', '{}', 'x') RETURNING id",
        )
        .bind(who)
        .bind(shared)
        .fetch_one(&pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO agent_run_message (run_id, seq, role, content) VALUES ($1, 1, 'user', '[]')").bind(id).execute(&pool).await.unwrap();
        runs.push(id);
    }
    erase_principal_rows(&pool, victim, PrincipalId(bystander), "admin").await.unwrap();
    let n = |id: Uuid| {
        let pool = pool.clone();
        async move { sqlx::query_scalar::<_, i64>("SELECT count(*) FROM agent_run_message WHERE run_id = $1").bind(id).fetch_one(&pool).await.unwrap() }
    };
    assert_eq!((n(runs[0]).await, n(runs[1]).await), (0, 1));
}

#[tokio::test]
async fn principal_erase_removes_roster_rows_and_counts() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "c1", "none").await;
    let victim = insert_user(&pool, "victim", None, "active").await;
    let other = insert_user(&pool, "other", None, "active").await;
    let admin = insert_user(&pool, "admin", None, "active").await;
    let mut convs = Vec::new();
    for r in ["g1", "g2"] {
        let Claimed::Owned(row) = claim_or_load(&pool, "c1", r, admin, false).await.unwrap() else { panic!("conv") };
        convs.push(row.id.0);
    }
    for (c, u) in [(convs[0], victim), (convs[1], victim), (convs[0], other)] {
        sqlx::query("INSERT INTO conversation_member (conversation_id, principal, reported_at) VALUES ($1, $2, now())")
            .bind(c)
            .bind(u)
            .execute(&pool)
            .await
            .unwrap();
    }
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#).bind(victim).execute(&pool).await.unwrap();
    let c = erase_principal_rows(&pool, victim, PrincipalId(admin), "admin").await.unwrap();
    assert_eq!(c.conversation_members_removed, 2);
    let left: Vec<Uuid> = sqlx::query_scalar("SELECT principal FROM conversation_member").fetch_all(&pool).await.unwrap();
    assert_eq!(left, vec![other]);
    let only_this = PrincipalEraseCounts { conversation_members_removed: 1, ..Default::default() };
    assert!(only_this.erased_something());
    let reason: String = sqlx::query_scalar("SELECT reason FROM authz_audit WHERE resource = $1 ORDER BY created_at DESC LIMIT 1")
        .bind(format!("user:{victim}"))
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(reason.contains("conversation_members_removed=2"), "{reason}");
    let again = erase_principal_rows(&pool, victim, PrincipalId(admin), "admin").await.unwrap();
    assert_eq!(again.conversation_members_removed, 0);
    assert!(!again.erased_something());
}

/// docs/specs/2026-12-02-v2-governance-docs-tests.md 2: a principal erase sets the model's rationale to NULL on every `authz_audit` and
/// `approval_request` row of the principal (a policy-path row with no turn or run id included), spares a bystander, counts only rows that
/// had one, and a re-run counts and audits nothing.
#[tokio::test]
async fn principal_erase_scrubs_rationale_on_audit_and_approval_rows_and_is_idempotent() {
    let (pool, _g, victim, bystander, _shared) = populated().await;
    for (who, tag) in [(victim, "victim"), (bystander, "bystander")] {
        // policy-path row: no turn id, no run id
        sqlx::query(
            "INSERT INTO authz_audit (principal, verb, resource, verdict, reason, rationale, created_at) \
             VALUES ($1, 'invoke', 'tool:t', 'deny', 'r', $2, now())",
        )
        .bind(who)
        .bind(format!("quotes the {tag}"))
        .execute(&pool)
        .await
        .unwrap();
        // approval-derived row, and a row that never had a rationale
        sqlx::query(
            "INSERT INTO authz_audit (principal, verb, resource, verdict, reason, turn_id, rationale, created_at) \
             VALUES ($1, 'invoke', 'approval:t', 'allow', 'approved', 'turn-a', $2, now()), \
                    ($1, 'invoke', 'approval:t', 'allow', 'approved', 'turn-b', NULL, now())",
        )
        .bind(who)
        .bind(format!("approval about the {tag}"))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO approval_request (id, principal, turn_id, channel_instance, conversation_ref, tool, source, reasons, arguments_sha256, \
                 state, expires_at, decided_at, rationale, owner_subject) \
             VALUES (gen_random_uuid(), $1, 'turn-a', 'c1', 'room', 'tool', '{}'::jsonb, '[]'::jsonb, 'x', 'approved', now() + interval '1 hour', now(), $2, 'phone'), \
                    (gen_random_uuid(), $1, 'turn-b', 'c1', 'room', 'tool', '{}'::jsonb, '[]'::jsonb, 'x', 'denied', now() + interval '1 hour', now(), NULL, 'phone')",
        )
        .bind(who)
        .bind(format!("request about the {tag}"))
        .execute(&pool)
        .await
        .unwrap();
    }
    let with_rationale = |who: Uuid| {
        let pool = pool.clone();
        async move {
            let a: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE principal = $1 AND rationale IS NOT NULL")
                .bind(who).fetch_one(&pool).await.unwrap();
            let r: i64 = sqlx::query_scalar("SELECT count(*) FROM approval_request WHERE principal = $1 AND rationale IS NOT NULL")
                .bind(who).fetch_one(&pool).await.unwrap();
            (a, r)
        }
    };
    assert_eq!(with_rationale(victim).await, (2, 1));
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#).bind(victim).execute(&pool).await.unwrap();

    let c = erase_principal_rows(&pool, victim, PrincipalId(bystander), "admin").await.unwrap();
    assert_eq!(c.rationale_scrubbed, 3, "two audit rows and one approval row had a rationale");
    assert_eq!(with_rationale(victim).await, (0, 0));
    assert_eq!(with_rationale(bystander).await, (2, 1), "a bystander's rows keep theirs");
    let subjects = |who: Uuid| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM approval_request WHERE principal = $1 AND owner_subject IS NOT NULL")
                .bind(who).fetch_one(&pool).await.unwrap()
        }
    };
    assert_eq!(subjects(victim).await, 0, "the channel-native owner id of the decided rows is cleared");
    assert_eq!(subjects(bystander).await, 2, "a bystander's rows keep theirs");
    // The facts stay.
    let kept: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE principal = $1 AND resource IN ('tool:t', 'approval:t')")
        .bind(victim).fetch_one(&pool).await.unwrap();
    assert_eq!(kept, 3);
    let reason: String = sqlx::query_scalar("SELECT reason FROM authz_audit WHERE resource = $1")
        .bind(format!("user:{victim}")).fetch_one(&pool).await.unwrap();
    assert!(reason.contains("rationale_scrubbed=3"), "{reason}");

    // Re-run: zeros, and no second audit row.
    let audits = |pool: PgPool| async move {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM authz_audit WHERE resource = $1")
            .bind(format!("user:{victim}")).fetch_one(&pool).await.unwrap()
    };
    let before = audits(pool.clone()).await;
    let again = erase_principal_rows(&pool, victim, PrincipalId(bystander), "admin").await.unwrap();
    assert_eq!(again.rationale_scrubbed, 0);
    assert!(!again.audited);
    assert_eq!(audits(pool.clone()).await, before);
}

fn egress_event(principal: Option<Uuid>, workload: Option<Uuid>, dest: &str) -> kubeclaw_store::egress::NewEvent {
    kubeclaw_store::egress::NewEvent {
        source: "broker",
        entry: "web".into(),
        dest: dest.into(),
        reason: "deny_list".into(),
        workload: workload.map(|w| w.to_string()),
        principal,
        turn: Some("t-late".into()),
        at: chrono::Utc::now(),
        count: 1,
    }
}

/// Erase deletes the user's egress events and workload rows (the bystander's stay), and what arrives afterwards is never attributed to the
/// erased user: the erase takes the ingest write lock and sets `erased_at` in its own transaction, and `ingest` drops an event whose user
/// (the token's, or the registered workload's) is erased. An event for a job that was registered before the erase is the "late backfill".
#[tokio::test]
async fn principal_erase_removes_egress_rows_including_a_late_backfill() {
    use kubeclaw_store::egress::{ingest, register_live_workload, Workload};
    let (pool, _g, victim, bystander, _shared) = populated().await;
    let (job_v, job_b) = (Uuid::new_v4(), Uuid::new_v4());
    for (job, who) in [(job_v, victim), (job_b, bystander)] {
        register_live_workload(&pool, &Workload { job_id: job, principal: who, turn_id: Some("t1".into()), call_id: None, tool: Some("fetch".into()), task_id: None, agent_run_id: None }).await.unwrap();
    }
    // Stored before the erase: one under the victim's job, one with only the victim's principal, one under a not-yet-registered workload of the
    // victim, and the bystander's.
    let unregistered = Uuid::new_v4();
    let got = ingest(
        &pool,
        &[
            egress_event(Some(victim), Some(job_v), "a.example:443"),
            egress_event(Some(victim), None, "b.example:443"),
            egress_event(Some(victim), Some(unregistered), "c.example:443"),
            egress_event(Some(bystander), Some(job_b), "d.example:443"),
        ],
    )
    .await
    .unwrap();
    assert_eq!((got.stored, got.dropped_erased), (4, 0));

    let c = erase_principal_rows(&pool, victim, PrincipalId(bystander), "admin").await.unwrap();
    assert_eq!(c.egress_rows_removed, 4, "three events and the victim's workload row");
    let left: Vec<(String, Option<Uuid>)> = sqlx::query_as("SELECT dest, principal FROM egress_event ORDER BY dest").fetch_all(&pool).await.unwrap();
    assert_eq!(left, vec![("d.example:443".to_string(), Some(bystander))]);
    let jobs: Vec<Uuid> = sqlx::query_scalar("SELECT job_id FROM egress_workload").fetch_all(&pool).await.unwrap();
    assert_eq!(jobs, vec![job_b]);

    // Late: the broker still reports for the victim's (already registered, now deleted) job and for the victim's turn (both dropped), and for a job
    // the victim tries to register after the erase (refused, so its event is parked unattributed). The bystander's event is stored.
    let late_job = Uuid::new_v4();
    register_live_workload(&pool, &Workload { job_id: late_job, principal: victim, turn_id: Some("t2".into()), call_id: None, tool: None, task_id: None, agent_run_id: None }).await.unwrap();
    let got = ingest(
        &pool,
        &[
            egress_event(Some(victim), Some(job_v), "a2.example:443"),
            egress_event(Some(victim), None, "b2.example:443"),
            egress_event(None, Some(late_job), "c2.example:443"),
            egress_event(Some(bystander), Some(job_b), "e.example:443"),
        ],
    )
    .await
    .unwrap();
    // The registration for the erased user was refused, so `c2` has no mapping: it is parked, unattributed. The other two are dropped.
    assert_eq!((got.stored, got.dropped_erased), (2, 2));
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM egress_event WHERE principal = $1 OR job_id = $2")
        .bind(victim)
        .bind(late_job)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n, 0, "nothing is attributed to the erased user again");
    let again = erase_principal_rows(&pool, victim, PrincipalId(bystander), "admin").await.unwrap();
    assert_eq!(again.egress_rows_removed, 0, "no workload row was registered after the erase");
}

/// Rows parked under `workload:<id>` (no user yet) stay put when the job's user is erased: the late registration is refused, and an
/// ingest for the job neither backfills nor stores anything under the erased user.
#[tokio::test]
async fn an_erased_users_parked_rows_are_not_backfilled_and_no_late_registration_lands() {
    use kubeclaw_store::egress::{ingest, register_live_workload, Workload};
    let (pool, _g, victim, bystander, _shared) = populated().await;
    let job = Uuid::new_v4();
    // Parked: the event names the job, carries no user and no mapping exists yet.
    let got = ingest(&pool, &[egress_event(None, Some(job), "parked.example:443")]).await.unwrap();
    assert_eq!(got.stored, 1);
    erase_principal_rows(&pool, victim, PrincipalId(bystander), "admin").await.unwrap();
    let wl = Workload { job_id: job, principal: victim, turn_id: Some("t".into()), call_id: None, tool: None, task_id: None, agent_run_id: None };
    register_live_workload(&pool, &wl).await.unwrap();
    let registered: i64 = sqlx::query_scalar("SELECT count(*) FROM egress_workload WHERE job_id = $1").bind(job).fetch_one(&pool).await.unwrap();
    assert_eq!(registered, 0, "no registration for an erased user");
    // Even if a row existed (registered in the window before the erase committed), the ingest drops the event before it moves anything.
    sqlx::query("INSERT INTO egress_workload (job_id, principal, turn_id) VALUES ($1, $2, 't')").bind(job).bind(victim).execute(&pool).await.unwrap();
    let got = ingest(&pool, &[egress_event(Some(victim), Some(job), "late.example:443")]).await.unwrap();
    assert_eq!((got.stored, got.dropped_erased), (0, 1));
    let rows: Vec<(String, String, Option<Uuid>)> = sqlx::query_as("SELECT scope, dest, principal FROM egress_event ORDER BY id").fetch_all(&pool).await.unwrap();
    assert_eq!(rows, vec![(format!("workload:{job}"), "parked.example:443".to_string(), None)], "the parked row was not moved under the erased user");
}

#[tokio::test]
async fn principal_erase_removes_notice_grants_and_reports_the_count() {
    let (pool, _g) = kubeclaw_test_support::fresh_db_with(
        sqlx::postgres::PgPoolOptions::new().max_connections(5),
    )
    .await;
    // Grants are written while the user is active; the erase runs once the user is disabled.
    let victim = insert_user(&pool, "victim", None, "active").await;
    let other = insert_user(&pool, "other", None, "active").await;
    let admin = insert_user(&pool, "admin", None, "active").await;
    for cap in ["echo", "scan"] {
        kubeclaw_store::notice_grant::grant(&pool, victim, cap, "c1", "room")
            .await
            .unwrap();
    }
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(victim)
        .execute(&pool)
        .await
        .unwrap();
    kubeclaw_store::notice_grant::grant(&pool, other, "echo", "c1", "room")
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO hook_notice (principal, capability, hook, channel_instance, conversation_ref, text, dedupe_key) \
         VALUES ($1, 'echo', 'direct', 'c1', 'room', 't', 'direct:echo:k')",
    )
    .bind(victim)
    .execute(&pool)
    .await
    .unwrap();
    let c = erase_principal_rows(&pool, victim, PrincipalId(admin), "admin")
        .await
        .unwrap();
    assert_eq!(c.notice_grants_removed, 2);
    assert_eq!(c.hook_notices_removed, 1, "the queued direct row goes too");
    let left: Vec<Uuid> = sqlx::query_scalar("SELECT principal FROM notice_grant")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(left, [other], "another user's grant stays");
    let again = erase_principal_rows(&pool, victim, PrincipalId(admin), "admin")
        .await
        .unwrap();
    assert_eq!(again.notice_grants_removed, 0, "idempotent");
}

/// docs/specs/2026-12-30-v2-run-file-export.md 8.10: the principal's exports go to `erasing` in the erase transaction.
#[tokio::test]
async fn the_erase_marks_exports_in_its_transaction() {
    let (pool, _g, victim, bystander, _shared) = populated().await;
    for (who, key) in [(victim, "k/victim"), (bystander, "k/bystander")] {
        sqlx::query(
            "INSERT INTO run_export (id, anchor_turn, principal, sandbox, path, size, object_key, state) \
             VALUES (gen_random_uuid(), 'turn-1', $1, 'box', 'secret-name.txt', 3, $2, 'uploading')",
        )
        .bind(who)
        .bind(key)
        .execute(&pool)
        .await
        .unwrap();
    }
    erase_principal_rows(&pool, victim, PrincipalId(bystander), "admin").await.unwrap();
    let rows: Vec<(String, String, String)> = sqlx::query_as("SELECT object_key, state, path FROM run_export ORDER BY object_key")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(
        rows,
        [
            ("k/bystander".to_string(), "uploading".to_string(), "secret-name.txt".to_string()),
            ("k/victim".to_string(), "erasing".to_string(), "[erased]".to_string()),
        ]
    );
}
