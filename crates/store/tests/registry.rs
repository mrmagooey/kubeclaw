//! Integration tests for `kubeclaw_store::registry` against a real
//! Postgres (the shared kubeclaw-test-support fixture) -- round trips, upsert-replaces, and the
//! `channel_manifest` in-use delete (R7).

use kubeclaw_store::registry::{
    delete_capability, delete_channel, delete_channel_instance, delete_tool, get_capability,
    get_channel, get_channel_instance, get_tool, hash_credential, list_capabilities, list_channels,
    list_tools, put_capability, put_channel, put_channel_instance, put_tool,
    rotate_channel_instance_credential, CapabilityManifest, ChannelInstance,
    ChannelInstancePutOutcome, ChannelManifest, ChannelPutOutcome, InUse, PutInstanceConflict, PutOutcome,
    RunAs, ScheduleInUse, ToolManifest, TypeChanged, Uses,
};
use kubeclaw_store::{channel_group_policy, GroupPolicy};
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;

async fn test_pool() -> (PgPool, kubeclaw_test_support::Guard) {
    // max_connections above the default (10): the concurrent-put race test
    // below fires ~20 simultaneous put_tool calls and needs enough real
    // connections in flight for the race window to actually open, not to
    // be serialized by pool exhaustion before it ever reaches the lock.
    kubeclaw_test_support::fresh_db_with(PgPoolOptions::new().max_connections(25)).await
}

const REAL_DIGEST: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

fn a_tool(name: &str, credentials: Vec<String>) -> ToolManifest {
    ToolManifest {
        requires_approval: false,
        parallel_safe: false,
        user_services: false,
        uses: Default::default(),
        name: name.to_string(),
        image: format!("ghcr.io/kubeclaw/{name}@sha256:{REAL_DIGEST}"),
        description: "a test tool".to_string(),
        args_json_schema: serde_json::json!({}),
        credentials,
        resources: serde_json::json!({}),
        timeout_seconds: 30,
        needs_workspace: false,
        identity_claims: None,
        background: None,
        scratch_mib: None,
        run_as: None,
        shm_mib: None,
        exec: None,
        volumes: vec![],
        network: None,
    }
}

#[tokio::test]
async fn tool_put_get_list_delete_round_trips() {
    let (pool, _c) = test_pool().await;

    assert_eq!(
        get_tool(&pool, "http_get").await.unwrap(),
        None,
        "must not exist yet"
    );

    let m = a_tool("http_get", vec!["echo-passthrough".to_string()]);
    let outcome = put_tool(&pool, &m).await.unwrap();
    assert_eq!(outcome, PutOutcome::Created);

    let fetched = get_tool(&pool, "http_get").await.unwrap();
    assert_eq!(fetched, Some(m.clone()));

    let listed = list_tools(&pool).await.unwrap();
    assert_eq!(listed, vec![m]);

    assert!(
        delete_tool(&pool, "http_get").await.unwrap(),
        "delete must report true for an existing row"
    );
    assert_eq!(get_tool(&pool, "http_get").await.unwrap(), None);
    assert!(
        !delete_tool(&pool, "http_get").await.unwrap(),
        "deleting a nonexistent row must report false, not error"
    );
}

#[tokio::test]
async fn put_tool_replaces_an_existing_row_and_reports_the_old_credentials() {
    let (pool, _c) = test_pool().await;

    let v1 = a_tool("http_get", vec!["echo-passthrough".to_string()]);
    assert_eq!(put_tool(&pool, &v1).await.unwrap(), PutOutcome::Created);

    let mut v2 = a_tool(
        "http_get",
        vec!["echo-passthrough".to_string(), "web-fetch".to_string()],
    );
    v2.description = "an updated description".to_string();
    let outcome = put_tool(&pool, &v2).await.unwrap();
    assert_eq!(
        outcome,
        PutOutcome::Updated {
            old_credentials: vec!["echo-passthrough".to_string()],
            old_user_credentials: vec![],
            old_identity_claims: None,
            old_hook_config: Default::default(),
            manifest_changed: true,
        }
    );

    let fetched = get_tool(&pool, "http_get").await.unwrap().unwrap();
    assert_eq!(
        fetched, v2,
        "the row must now reflect the new manifest, not the old one"
    );
    assert_eq!(
        list_tools(&pool).await.unwrap().len(),
        1,
        "an upsert must not create a second row"
    );
}

fn a_capability(name: &str) -> CapabilityManifest {
    CapabilityManifest {
        upstream: None,
        tools: None,
        approval_tools: Vec::new(),
        parallel_tools: Vec::new(),
        uses: Default::default(),
        name: name.to_string(),
        image: format!("ghcr.io/kubeclaw/{name}@sha256:{REAL_DIGEST}"),
        endpoint: "http://capability-echo:8080/mcp".to_string(),
        credentials: vec![],
        user_credentials: Vec::new(),
        hooks: vec!["kubeclaw/on_turn_pre".to_string()],
        hook_config: Default::default(),
        identity_claims: None,
        workload: None,
        tool_timeouts: Default::default(),
    }
}

#[tokio::test]
async fn capability_put_get_list_delete_round_trips() {
    let (pool, _c) = test_pool().await;
    let m = a_capability("echo");
    assert_eq!(
        put_capability(&pool, &m).await.unwrap(),
        PutOutcome::Created
    );
    assert_eq!(
        get_capability(&pool, "echo").await.unwrap(),
        Some(m.clone())
    );
    assert_eq!(list_capabilities(&pool).await.unwrap(), vec![m]);
    assert!(delete_capability(&pool, "echo").await.unwrap());
    assert_eq!(get_capability(&pool, "echo").await.unwrap(), None);
}

fn a_channel(type_: &str) -> ChannelManifest {
    ChannelManifest {
        type_: type_.to_string(),
        image: Some(format!(
            "ghcr.io/kubeclaw/kubeclaw-channel-{type_}@sha256:{REAL_DIGEST}"
        )),
        credential_mode: "brokered".to_string(),
        verification: "none".to_string(),
        features: Some(serde_json::json!({
            "streaming": false, "attachments": false, "threads": false,
            "reactions": false, "max_message_bytes": 65536
        })),
        allowed_entries: vec!["some-credential".to_string()],
        verification_config: None,
    }
}

/// B1/B2: `allowed_entries` round-trips through a real `put_channel`/
/// `get_channel`, and an update REPLACES the list rather than merging it --
/// the same upsert semantics `image`/`credential_mode`/`verification`
/// already have.
#[tokio::test]
async fn channel_allowed_entries_round_trips_through_put_and_get() {
    let (pool, _c) = test_pool().await;
    let m = a_channel("signal-rt");
    put_channel(&pool, &m).await.unwrap();
    let fetched = get_channel(&pool, "signal-rt").await.unwrap().unwrap();
    assert_eq!(fetched.allowed_entries, vec!["some-credential".to_string()]);

    let updated = ChannelManifest {
        allowed_entries: vec!["other-credential".to_string()],
        ..a_channel("signal-rt")
    };
    put_channel(&pool, &updated).await.unwrap();
    let fetched2 = get_channel(&pool, "signal-rt").await.unwrap().unwrap();
    assert_eq!(
        fetched2.allowed_entries,
        vec!["other-credential".to_string()]
    );
}

/// B2: a row inserted with no `allowed_entries` column named at all
/// (simulating a pre-migration-0020 row surviving the ALTER TABLE)
/// backfills to an empty list, not NULL and not an error.
#[tokio::test]
async fn channel_allowed_entries_defaults_to_empty_for_a_pre_existing_row() {
    let (pool, _c) = test_pool().await;
    sqlx::query(
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features) \
         VALUES ('legacy-signal', $1, 'local', 'none', '{}'::jsonb)",
    )
    .bind(format!(
        "ghcr.io/kubeclaw/kubeclaw-channel-legacy-signal@sha256:{REAL_DIGEST}"
    ))
    .execute(&pool)
    .await
    .unwrap();
    let fetched = get_channel(&pool, "legacy-signal").await.unwrap().unwrap();
    assert_eq!(fetched.allowed_entries, Vec::<String>::new());
}

/// Risk 97 gap-closure, Task 1: `verification_config` round-trips through
/// a real `put_channel`/`get_channel` for a `signed_webhook`-typed manifest
/// -- the same upsert path every other field already proves, now carrying
/// the new JSONB column too.
#[tokio::test]
async fn channel_manifest_verification_config_round_trips_through_put_and_get() {
    let (pool, _c) = test_pool().await;
    let m = ChannelManifest {
        verification: "signed_webhook".to_string(),
        verification_config: Some(serde_json::json!({
            "signature_header": "x-slack-signature",
            "timestamp_header": "x-slack-request-timestamp",
            "basestring_template": "v0:{timestamp}:{body}",
            "identity": {"subject_pointer": "/event/user", "namespace_pointer": "/team_id"},
            "text_pointer": "/event/text",
            "conversation_pointer": "/event/channel"
        })),
        ..a_channel("slack-rt")
    };
    put_channel(&pool, &m).await.unwrap();
    let fetched = get_channel(&pool, "slack-rt").await.unwrap().unwrap();
    assert_eq!(fetched, m);
}

#[tokio::test]
async fn channel_put_get_list_delete_round_trips() {
    let (pool, _c) = test_pool().await;
    let m = a_channel("http");
    assert_eq!(
        put_channel(&pool, &m).await.unwrap(),
        ChannelPutOutcome::Created
    );
    assert_eq!(get_channel(&pool, "http").await.unwrap(), Some(m.clone()));
    assert_eq!(list_channels(&pool).await.unwrap(), vec![m]);
    assert!(delete_channel(&pool, "http").await.unwrap());
    assert_eq!(get_channel(&pool, "http").await.unwrap(), None);
}

/// R2 applied to `channel_manifest`: `credential_mode`/`verification` carry
/// no `credentials` column but are just as load-bearing -- a change takes
/// effect for every existing `channel_instance` of this type on the very
/// next turn. `put_channel` must report the OLD values on an update, not an
/// always-empty placeholder. Mutation that must make this test fail: read
/// the NEW `credential_mode`/`verification` instead of the OLD ones (or
/// read them after the `INSERT ... ON CONFLICT` instead of before).
#[tokio::test]
async fn put_channel_replaces_an_existing_row_and_reports_the_old_credential_mode_and_verification()
{
    let (pool, _c) = test_pool().await;

    let mut v1 = a_channel("http");
    v1.credential_mode = "brokered".to_string();
    v1.verification = "none".to_string();
    assert_eq!(
        put_channel(&pool, &v1).await.unwrap(),
        ChannelPutOutcome::Created
    );

    let mut v2 = a_channel("http");
    v2.credential_mode = "local".to_string();
    v2.verification = "oidc_jwt".to_string();
    let outcome = put_channel(&pool, &v2).await.unwrap();
    assert_eq!(
        outcome,
        ChannelPutOutcome::Updated {
            old_credential_mode: "brokered".to_string(),
            old_verification: "none".to_string(),
        },
        "an update must report the OLD credential_mode/verification, not the new ones"
    );

    let fetched = get_channel(&pool, "http").await.unwrap().unwrap();
    assert_eq!(
        fetched, v2,
        "the row must now reflect the new manifest, not the old one"
    );
}

/// R7, the security property under test: a `channel_manifest` still
/// referenced by a `channel_instance` must refuse to delete, and the row
/// must survive. Mutation that must make this test fail: replace
/// `delete_channel`'s SQLSTATE-23503 match arm with `Err(e) => Err(e.into())`
/// (i.e. let the raw FK-violation error propagate untyped) -- the
/// `downcast_ref::<InUse>()` assertion below would then fail.
#[tokio::test]
async fn deleting_a_still_referenced_channel_manifest_is_refused_and_the_row_survives() {
    let (pool, _c) = test_pool().await;
    let m = a_channel("http");
    put_channel(&pool, &m).await.unwrap();

    // Positive control first: an UNREFERENCED channel manifest of the same
    // shape deletes cleanly, so the refusal below is about the reference,
    // not about delete_channel being broken outright.
    let unreferenced = a_channel("http-unreferenced");
    put_channel(&pool, &unreferenced).await.unwrap();
    assert!(delete_channel(&pool, "http-unreferenced").await.unwrap());

    sqlx::query(
        "INSERT INTO channel_instance (id, type, config) VALUES ('http-main', 'http', '{}'::jsonb)",
    )
    .execute(&pool)
    .await
    .expect("insert channel_instance referencing 'http'");

    let err = delete_channel(&pool, "http").await.unwrap_err();
    assert!(
        err.downcast_ref::<InUse>().is_some(),
        "must be the typed InUse error, not a raw database error: {err:?}"
    );

    let survives = get_channel(&pool, "http").await.unwrap();
    assert_eq!(survives, Some(m), "the row must survive a refused delete");
}

/// Concurrency (put_tool must serialise writers on the same name): under
/// READ COMMITTED, two concurrent `put_tool` calls for a name with no
/// existing row can both read `None` and both report `Created` (create
/// race), or both read the same stale pre-image and both report the same
/// `old_credentials` (update race, and the audit log then misses a
/// credential change). Fires ~20 concurrent `put_tool` calls on one
/// brand-new name, each with a distinct credential set, and asserts
/// exactly one `Created` and that every `Updated`'s `old_credentials`
/// equals a credential set some OTHER call actually wrote -- never a
/// fabricated value. Mutation that must make this test fail: remove the
/// `pg_advisory_xact_lock` line from `put_tool`.
#[tokio::test]
async fn concurrent_put_tool_on_one_name_serializes_and_never_fabricates_old_credentials() {
    let (pool, _c) = test_pool().await;

    const N: usize = 20;
    let name = "concurrent-tool";
    let credential_sets: Vec<Vec<String>> = (0..N).map(|i| vec![format!("cred-{i}")]).collect();

    let mut handles = Vec::with_capacity(N);
    for creds in &credential_sets {
        let pool = pool.clone();
        let m = ToolManifest {
            requires_approval: false,
            parallel_safe: false,
            user_services: false,
            uses: Default::default(),
            name: name.to_string(),
            image: format!("ghcr.io/kubeclaw/{name}@sha256:{REAL_DIGEST}"),
            description: "a concurrently-written test tool".to_string(),
            args_json_schema: serde_json::json!({}),
            credentials: creds.clone(),
            resources: serde_json::json!({}),
            timeout_seconds: 30,
            needs_workspace: false,
            identity_claims: None,
            background: None,
            scratch_mib: None,
            run_as: None,
            shm_mib: None,
            exec: None,
            volumes: vec![],
            network: None,
        };
        handles.push(tokio::spawn(async move { put_tool(&pool, &m).await }));
    }

    let mut created_count = 0;
    let mut updated_old_sets = Vec::with_capacity(N - 1);
    for h in handles {
        match h
            .await
            .expect("task must not panic")
            .expect("put_tool must not error")
        {
            PutOutcome::Created => created_count += 1,
            PutOutcome::Updated {
                old_credentials, ..
            } => updated_old_sets.push(old_credentials),
        }
    }

    assert_eq!(
        created_count, 1,
        "exactly one of {N} concurrent puts on a brand-new name must observe no existing row"
    );
    assert_eq!(updated_old_sets.len(), N - 1);
    for old in &updated_old_sets {
        assert!(
            credential_sets.contains(old),
            "an Updated's old_credentials must be a set some caller actually wrote, never a fabricated value: {old:?}"
        );
    }
}

async fn seed_channel_manifest(pool: &PgPool, type_: &str) {
    sqlx::query(
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features) \
         VALUES ($1, $2, 'brokered', 'none', '{}'::jsonb)",
    )
    .bind(type_)
    .bind(format!("ghcr.io/kubeclaw/{type_}@sha256:{REAL_DIGEST}"))
    .execute(pool)
    .await
    .expect("insert channel_manifest");
}

#[tokio::test]
async fn put_channel_instance_creates_and_mints_a_credential_exactly_once() {
    let (pool, _c) = test_pool().await;
    seed_channel_manifest(&pool, "http").await;

    let outcome = put_channel_instance(
        &pool,
        "inst-1",
        "http",
        &serde_json::json!({"k": "v"}),
        None,
        None,
        None,
        None,
        None,
        GroupPolicy::DmOnly,
        &Default::default(),
        None,
    )
    .await
    .unwrap();
    let credential = match outcome {
        ChannelInstancePutOutcome::Created { credential, .. } => credential,
        other => panic!("expected Created on a brand-new id, got {other:?}"),
    };
    assert_eq!(
        credential.len(),
        64,
        "the plaintext credential is 64 hex chars"
    );

    let stored_hash: Option<String> =
        sqlx::query_scalar("SELECT credential_ref FROM channel_instance WHERE id = 'inst-1'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        stored_hash,
        Some(hash_credential(&credential)),
        "the stored credential_ref must be the hash, never the plaintext"
    );
    assert_ne!(
        stored_hash.unwrap(),
        credential,
        "the plaintext credential must never be stored verbatim"
    );

    let fetched = get_channel_instance(&pool, "inst-1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        fetched,
        ChannelInstance {
            conversation_retention_days: None,
            oidc: None,
            system_prompt: None,
            id: "inst-1".to_string(),
            type_: "http".to_string(),
            config: serde_json::json!({"k": "v"}),
            ceiling_role: None,
            verification_credential: None,
            verification_namespace: None,
            group_policy: GroupPolicy::DmOnly,
            output: Default::default(),
        }
    );
}

/// A4, the security property under test: an UPDATE to an existing instance
/// never mints or returns a new credential -- the stored hash must be
/// byte-identical before and after. Positive control: the create's own
/// return already proves minting happens on create (test above). Mutation
/// that must make this fail: have the `Some(existing_type)` branch also
/// mint and overwrite `credential_ref`.
#[tokio::test]
async fn put_channel_instance_on_an_existing_id_updates_config_and_never_touches_the_credential() {
    let (pool, _c) = test_pool().await;
    seed_channel_manifest(&pool, "http").await;

    let created = put_channel_instance(
        &pool,
        "inst-2",
        "http",
        &serde_json::json!({}),
        None,
        None,
        None,
        None,
        None,
        GroupPolicy::DmOnly,
        &Default::default(),
        None,
    )
    .await
    .unwrap();
    let original_hash: String =
        sqlx::query_scalar("SELECT credential_ref FROM channel_instance WHERE id = 'inst-2'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(matches!(created, ChannelInstancePutOutcome::Created { .. }));

    let updated = put_channel_instance(
        &pool,
        "inst-2",
        "http",
        &serde_json::json!({"new": true}),
        None,
        None,
        None,
        None,
        None,
        GroupPolicy::DmOnly,
        &Default::default(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        updated,
        ChannelInstancePutOutcome::Updated {
            previous_group_policy: GroupPolicy::DmOnly,
            previous_output: Default::default(),
            previous_conversation_retention_days: None,
            previous_oidc: None,
            purged_group_memberships: 0,
        }
    );

    let after_hash: String =
        sqlx::query_scalar("SELECT credential_ref FROM channel_instance WHERE id = 'inst-2'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        original_hash, after_hash,
        "an update must never mint or change the credential"
    );
    let fetched = get_channel_instance(&pool, "inst-2")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(fetched.config, serde_json::json!({"new": true}));
}

#[tokio::test]
async fn put_channel_instance_refuses_to_change_type_on_an_existing_id() {
    let (pool, _c) = test_pool().await;
    seed_channel_manifest(&pool, "http").await;
    seed_channel_manifest(&pool, "matrix").await;

    put_channel_instance(
        &pool,
        "inst-3",
        "http",
        &serde_json::json!({}),
        None,
        None,
        None,
        None,
        None,
        GroupPolicy::DmOnly,
        &Default::default(),
        None,
    )
    .await
    .unwrap();

    let err = put_channel_instance(
        &pool,
        "inst-3",
        "matrix",
        &serde_json::json!({}),
        None,
        None,
        None,
        None,
        None,
        GroupPolicy::DmOnly,
        &Default::default(),
        None,
    )
    .await
    .unwrap_err();
    assert!(err.downcast_ref::<TypeChanged>().is_some());

    // The row must survive unchanged.
    let fetched = get_channel_instance(&pool, "inst-3")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(fetched.type_, "http");
}

/// Positive control (rotate on a real instance) plus the property under
/// test: the OLD hash must differ from the new one, and rotating a
/// nonexistent instance returns `None`, not an error.
#[tokio::test]
async fn rotate_channel_instance_credential_replaces_the_hash_and_reports_none_for_a_missing_instance(
) {
    let (pool, _c) = test_pool().await;
    seed_channel_manifest(&pool, "http").await;
    let created = put_channel_instance(
        &pool,
        "inst-4",
        "http",
        &serde_json::json!({}),
        None,
        None,
        None,
        None,
        None,
        GroupPolicy::DmOnly,
        &Default::default(),
        None,
    )
    .await
    .unwrap();
    let ChannelInstancePutOutcome::Created {
        credential: original,
        ..
    } = created
    else {
        panic!("expected Created");
    };

    let rotated = rotate_channel_instance_credential(&pool, "inst-4")
        .await
        .unwrap()
        .expect("rotating an existing instance must return a new credential");
    assert_ne!(
        rotated, original,
        "rotate must mint a genuinely new credential"
    );

    let stored_hash: String =
        sqlx::query_scalar("SELECT credential_ref FROM channel_instance WHERE id = 'inst-4'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(stored_hash, hash_credential(&rotated));
    assert_ne!(
        stored_hash,
        hash_credential(&original),
        "the OLD credential's hash must no longer be what is stored -- it is invalid immediately"
    );

    assert_eq!(
        rotate_channel_instance_credential(&pool, "no-such-instance")
            .await
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn delete_channel_instance_removes_the_row_and_every_ceiling_binding() {
    let (pool, _c) = test_pool().await;
    seed_channel_manifest(&pool, "http").await;
    put_channel_instance(
        &pool,
        "inst-5",
        "http",
        &serde_json::json!({}),
        None,
        None,
        None,
        None,
        None,
        GroupPolicy::DmOnly,
        &Default::default(),
        None,
    )
    .await
    .unwrap();

    let role_id: uuid::Uuid =
        sqlx::query_scalar("INSERT INTO role (name) VALUES ('ceiling-role-1') RETURNING id")
            .fetch_one(&pool)
            .await
            .unwrap();
    sqlx::query(
        "INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, 'channel_instance', 'inst-5')",
    )
    .bind(role_id)
    .execute(&pool)
    .await
    .unwrap();

    assert!(delete_channel_instance(&pool, "inst-5").await.unwrap());
    assert_eq!(get_channel_instance(&pool, "inst-5").await.unwrap(), None);

    let remaining_bindings: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM role_binding WHERE subject_kind = 'channel_instance' AND subject_id = 'inst-5'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        remaining_bindings, 0,
        "the ceiling binding must be gone too"
    );

    assert!(
        !delete_channel_instance(&pool, "inst-5").await.unwrap(),
        "deleting an already-gone instance reports false, not an error"
    );
}

/// A4, the security property under test: a channel_instance still
/// referenced by a `schedule` row must refuse to delete, and BOTH the
/// instance and its bindings must survive untouched. Positive control: an
/// unreferenced instance (the test above) deletes cleanly. Mutation that
/// must make this fail: delete the `has_schedule` check (or reorder it
/// after the two DELETE statements).
#[tokio::test]
async fn delete_channel_instance_refuses_while_a_schedule_references_it() {
    let (pool, _c) = test_pool().await;
    seed_channel_manifest(&pool, "http").await;
    put_channel_instance(
        &pool,
        "inst-6",
        "http",
        &serde_json::json!({}),
        None,
        None,
        None,
        None,
        None,
        GroupPolicy::DmOnly,
        &Default::default(),
        None,
    )
    .await
    .unwrap();

    let role_id: uuid::Uuid =
        sqlx::query_scalar("INSERT INTO role (name) VALUES ('ceiling-role-2') RETURNING id")
            .fetch_one(&pool)
            .await
            .unwrap();
    sqlx::query(
        "INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, 'channel_instance', 'inst-6')",
    )
    .bind(role_id)
    .execute(&pool)
    .await
    .unwrap();

    let user_id: uuid::Uuid = sqlx::query_scalar(
        r#"INSERT INTO "user" (username, status) VALUES ('sched-owner', 'active') RETURNING id"#,
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO schedule (principal, channel_instance_id, conversation_ref, payload, trigger_kind, cron_expr, next_fire_at) \
         VALUES ($1, 'inst-6', 'conv-1', 'payload', 'cron', '0 0 * * * *', now() + interval '1 hour')",
    )
    .bind(user_id)
    .execute(&pool)
    .await
    .expect("insert schedule");

    let err = delete_channel_instance(&pool, "inst-6").await.unwrap_err();
    assert!(err.downcast_ref::<ScheduleInUse>().is_some());

    assert!(get_channel_instance(&pool, "inst-6")
        .await
        .unwrap()
        .is_some());
    let remaining_bindings: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM role_binding WHERE subject_kind = 'channel_instance' AND subject_id = 'inst-6'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        remaining_bindings, 1,
        "the ceiling binding must survive a refused delete too"
    );
}

/// Risk 97 gap-closure (docs/specs/2026-10-01-v2-signed-webhook.md, Task 1):
/// `verification_credential`/`verification_namespace` round-trip through a
/// real `put_channel_instance`/`get_channel_instance`.
#[tokio::test]
async fn put_channel_instance_persists_verification_credential_and_namespace() {
    let (pool, _c) = test_pool().await;
    seed_channel_manifest(&pool, "slack").await;

    put_channel_instance(
        &pool,
        "slack-1",
        "slack",
        &serde_json::json!({}),
        None,
        Some("slack-prod-signing-secret"),
        Some("T0123456"),
        None,
        None,
        GroupPolicy::DmOnly,
        &Default::default(),
        None,
    )
    .await
    .unwrap();

    let got = get_channel_instance(&pool, "slack-1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        got.verification_credential,
        Some("slack-prod-signing-secret".to_string())
    );
    assert_eq!(got.verification_namespace, Some("T0123456".to_string()));
}

/// Positive control for the test above: an ordinary (e.g. "http"-typed)
/// instance is unaffected -- both new columns stay NULL.
#[tokio::test]
async fn put_channel_instance_with_no_verification_fields_leaves_them_null() {
    let (pool, _c) = test_pool().await;
    seed_channel_manifest(&pool, "http").await;

    put_channel_instance(
        &pool,
        "http-1",
        "http",
        &serde_json::json!({}),
        None,
        None,
        None,
        None,
        None,
        GroupPolicy::DmOnly,
        &Default::default(),
        None,
    )
    .await
    .unwrap();

    let got = get_channel_instance(&pool, "http-1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got.verification_credential, None);
    assert_eq!(got.verification_namespace, None);
}

/// V20: the partial unique index on `verification_credential`, exercised
/// directly against real Postgres (not just read off the migration file).
/// Positive control: the first instance that names the credential succeeds
/// (the test would pass vacuously if `put_channel_instance` itself were
/// broken and nothing ever got far enough to collide).
#[tokio::test]
async fn two_instances_sharing_one_verification_credential_is_refused() {
    let (pool, _c) = test_pool().await;
    seed_channel_manifest(&pool, "slack").await;

    put_channel_instance(
        &pool,
        "slack-1",
        "slack",
        &serde_json::json!({}),
        None,
        Some("shared-secret"),
        Some("T1"),
        None,
        None,
        GroupPolicy::DmOnly,
        &Default::default(),
        None,
    )
    .await
    .unwrap();

    let err = put_channel_instance(
        &pool,
        "slack-2",
        "slack",
        &serde_json::json!({}),
        None,
        Some("shared-secret"),
        Some("T2"),
        None,
        None,
        GroupPolicy::DmOnly,
        &Default::default(),
        None,
    )
    .await
    .unwrap_err();
    assert_eq!(
        err.downcast_ref::<PutInstanceConflict>().copied(),
        Some(PutInstanceConflict::VerificationCredentialInUse),
        "a second instance naming an already-claimed verification_credential must violate the partial unique index"
    );
}

/// A type with no `channel_manifest` row trips the FK (23503) and comes
/// back classified as `UnknownChannelType`.
#[tokio::test]
async fn put_channel_instance_with_an_unknown_type_is_classified() {
    let (pool, _c) = test_pool().await;
    let err = put_channel_instance(
        &pool,
        "orphan",
        "no-such-type",
        &serde_json::json!({}),
        None,
        None,
        None,
        None,
        None,
        GroupPolicy::DmOnly,
        &Default::default(),
        None,
    )
    .await
    .unwrap_err();
    assert_eq!(
        err.downcast_ref::<PutInstanceConflict>().copied(),
        Some(PutInstanceConflict::UnknownChannelType)
    );
}

/// Positive control for the test above, in the same test so the refusal
/// can't pass vacuously: many instances with a NULL verification_credential
/// (the ordinary, non-signed_webhook case) are all allowed -- the partial
/// index exempts every NULL.
#[tokio::test]
async fn many_instances_with_a_null_verification_credential_are_all_allowed() {
    let (pool, _c) = test_pool().await;
    seed_channel_manifest(&pool, "http").await;

    for id in ["http-null-1", "http-null-2", "http-null-3"] {
        put_channel_instance(
            &pool,
            id,
            "http",
            &serde_json::json!({}),
            None,
            None,
            None,
            None,
            None,
            GroupPolicy::DmOnly,
            &Default::default(),
            None,
        )
        .await
        .unwrap();
    }

    for id in ["http-null-1", "http-null-2", "http-null-3"] {
        let got = get_channel_instance(&pool, id).await.unwrap().unwrap();
        assert_eq!(got.verification_credential, None);
    }
}

#[tokio::test]
async fn malformed_uses_jsonb_reads_as_empty_while_a_sibling_keeps_its_uses() {
    let (pool, _c) = test_pool().await;
    let declared = Uses {
        llm: true,
        embeddings: true,
        chat: false,
        capabilities: vec!["x".to_string()],
        ..Default::default()
    };
    for (n, u) in [("good", declared.clone()), ("bad", declared.clone())] {
        let mut t = a_tool(n, vec![]);
        t.uses = u.clone();
        put_tool(&pool, &t).await.unwrap();
        let mut c = a_capability(n);
        c.uses = u;
        put_capability(&pool, &c).await.unwrap();
    }
    sqlx::query("UPDATE tool_manifest SET uses = '\"garbage\"'::jsonb WHERE name = 'bad'")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE capability_manifest SET uses = '\"garbage\"'::jsonb WHERE name = 'bad'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        get_tool(&pool, "good").await.unwrap().unwrap().uses,
        declared
    );
    assert_eq!(
        get_tool(&pool, "bad").await.unwrap().unwrap().uses,
        Uses::default()
    );
    assert_eq!(
        get_capability(&pool, "good").await.unwrap().unwrap().uses,
        declared
    );
    assert_eq!(
        get_capability(&pool, "bad").await.unwrap().unwrap().uses,
        Uses::default()
    );
    // Turn-loop loader: same behaviour, and the declared uses round-trip.
    let rows = kubeclaw_store::capability::load_all_capability_manifests(&pool)
        .await
        .unwrap();
    let uses_of = |n: &str| rows.iter().find(|r| r.name == n).unwrap().uses.clone();
    assert_eq!(uses_of("good"), declared);
    assert_eq!(uses_of("bad"), Uses::default());
    // Default control: a manifest stored with no uses loads as default.
    put_capability(&pool, &a_capability("plain")).await.unwrap();
    let rows = kubeclaw_store::capability::load_all_capability_manifests(&pool)
        .await
        .unwrap();
    assert_eq!(
        rows.iter().find(|r| r.name == "plain").unwrap().uses,
        Uses::default()
    );
}

#[tokio::test]
async fn identity_claims_round_trip_and_put_reports_the_previous_declaration() {
    let (pool, _c) = kubeclaw_test_support::fresh_db().await;
    let mut m = kubeclaw_store::registry::ToolManifest {
        requires_approval: false,
        parallel_safe: false,
        user_services: false,
        name: "claims_tool".into(),
        image: format!("ex.com/claims_tool@sha256:{}", "0".repeat(64)),
        description: "d".into(),
        args_json_schema: serde_json::json!({"type": "object"}),
        credentials: vec![],
        resources: serde_json::json!({}),
        timeout_seconds: 30,
        needs_workspace: false,
        uses: Default::default(),
        identity_claims: None,
        background: None,
        scratch_mib: None,
        run_as: None,
        shm_mib: None,
        exec: None,
        volumes: vec![],
        network: None,
    };
    assert_eq!(
        kubeclaw_store::registry::put_tool(&pool, &m).await.unwrap(),
        PutOutcome::Created
    );
    assert_eq!(
        kubeclaw_store::registry::get_tool(&pool, "claims_tool")
            .await
            .unwrap()
            .unwrap()
            .identity_claims,
        None
    );
    m.identity_claims =
        Some(serde_json::from_value(serde_json::json!({"username": true})).unwrap());
    let first = kubeclaw_store::registry::put_tool(&pool, &m).await.unwrap();
    assert!(
        matches!(
            first,
            PutOutcome::Updated {
                old_identity_claims: None,
                ..
            }
        ),
        "{first:?}"
    );
    m.identity_claims = Some(serde_json::from_value(serde_json::json!({"email": true})).unwrap());
    let second = kubeclaw_store::registry::put_tool(&pool, &m).await.unwrap();
    match second {
        PutOutcome::Updated {
            old_identity_claims: Some(old),
            ..
        } => assert!(old.username && !old.email),
        other => panic!("expected the previous declaration back: {other:?}"),
    }
    let got = kubeclaw_store::registry::get_tool(&pool, "claims_tool")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got.identity_claims, m.identity_claims);
    // capabilities carry it too
    let cap = kubeclaw_store::registry::CapabilityManifest {
        upstream: None,
        tools: None,
        approval_tools: Vec::new(),
        parallel_tools: Vec::new(),
        name: "claims_cap".into(),
        image: format!("ex.com/claims_cap@sha256:{}", "0".repeat(64)),
        endpoint: "http://claims_cap:8080/mcp".into(),
        credentials: vec![],
        user_credentials: Vec::new(),
        hooks: vec![],
        hook_config: Default::default(),
        uses: Default::default(),
        identity_claims: Some(serde_json::from_value(serde_json::json!({"groups": true})).unwrap()),
        workload: None,
        tool_timeouts: Default::default(),
    };
    kubeclaw_store::registry::put_capability(&pool, &cap)
        .await
        .unwrap();
    let rows = kubeclaw_store::capability::load_all_capability_manifests(&pool)
        .await
        .unwrap();
    assert_eq!(
        rows.iter()
            .find(|r| r.name == "claims_cap")
            .unwrap()
            .identity_claims,
        cap.identity_claims
    );
}

#[tokio::test]
async fn a_tool_s_background_declaration_round_trips_through_the_column_and_is_omitted_when_absent()
{
    use kubeclaw_store::registry::BackgroundDecl;
    let (pool, _c) = test_pool().await;
    let mut m = a_tool("scan_site", vec![]);
    m.background = Some(BackgroundDecl {
        deadline_seconds: 14400,
        reporting: false,
    });
    put_tool(&pool, &m).await.unwrap();
    assert_eq!(
        get_tool(&pool, "scan_site")
            .await
            .unwrap()
            .unwrap()
            .background,
        Some(BackgroundDecl {
            deadline_seconds: 14400,
            reporting: false,
        })
    );
    let col: Option<i32> = sqlx::query_scalar(
        "SELECT background_deadline_seconds FROM tool_manifest WHERE name = 'scan_site'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(col, Some(14400));
    // Re-registering WITHOUT it clears the column (the declaration is the manifest's, not sticky).
    let mut plain = a_tool("scan_site", vec![]);
    plain.background = None;
    put_tool(&pool, &plain).await.unwrap();
    let col: Option<i32> = sqlx::query_scalar(
        "SELECT background_deadline_seconds FROM tool_manifest WHERE name = 'scan_site'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(col, None);
    assert_eq!(
        get_tool(&pool, "scan_site")
            .await
            .unwrap()
            .unwrap()
            .background,
        None
    );
    // The boundaries are accepted and listed.
    for (name, d) in [("bg_one", 1u32), ("bg_max", 604800)] {
        let mut b = a_tool(name, vec![]);
        b.background = Some(BackgroundDecl {
            deadline_seconds: d,
            reporting: false,
        });
        put_tool(&pool, &b).await.unwrap();
    }
    let listed = list_tools(&pool).await.unwrap();
    assert_eq!(
        listed
            .iter()
            .find(|t| t.name == "bg_max")
            .unwrap()
            .background
            .unwrap()
            .deadline_seconds,
        604800
    );
    // Serialization omits `background` when None; an unknown key inside it is refused by serde itself.
    assert!(serde_json::to_value(&plain)
        .unwrap()
        .get("background")
        .is_none());
    assert!(serde_json::from_value::<BackgroundDecl>(
        serde_json::json!({"deadline_seconds": 5, "x": 1})
    )
    .is_err());
    // Out-of-range through put_tool is refused by the table CHECK (defence in depth behind the schema).
    let mut bad = a_tool("bg_bad", vec![]);
    bad.background = Some(BackgroundDecl {
        deadline_seconds: 604801,
        reporting: false,
    });
    assert!(put_tool(&pool, &bad).await.is_err());
}

#[tokio::test]
async fn a_tool_s_scratch_mib_round_trips_through_the_column_get_and_list_and_is_omitted_when_absent() {
    let (pool, _c) = test_pool().await;
    let mut m = a_tool("pandoc", vec![]);
    m.scratch_mib = Some(512);
    put_tool(&pool, &m).await.unwrap();
    let got = get_tool(&pool, "pandoc").await.unwrap().unwrap();
    assert_eq!(got.scratch_mib, Some(512));
    assert_eq!(serde_json::to_value(&got).unwrap()["scratch_mib"], 512, "GET shows it");
    let col: Option<i32> =
        sqlx::query_scalar("SELECT scratch_mib FROM tool_manifest WHERE name = 'pandoc'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(col, Some(512));
    let listed = list_tools(&pool).await.unwrap();
    assert_eq!(listed.iter().find(|t| t.name == "pandoc").unwrap().scratch_mib, Some(512));
    // The registry stores the value as submitted (no clamp here: the ceiling is applied at dispatch).
    m.scratch_mib = Some(65536);
    put_tool(&pool, &m).await.unwrap();
    assert_eq!(get_tool(&pool, "pandoc").await.unwrap().unwrap().scratch_mib, Some(65536));
    // Re-registering WITHOUT it clears the column (the field is the manifest's, not sticky), and GET omits the key.
    put_tool(&pool, &a_tool("pandoc", vec![])).await.unwrap();
    let col: Option<i32> =
        sqlx::query_scalar("SELECT scratch_mib FROM tool_manifest WHERE name = 'pandoc'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(col, None);
    let got = get_tool(&pool, "pandoc").await.unwrap().unwrap();
    assert_eq!(got.scratch_mib, None);
    assert!(serde_json::to_value(&got).unwrap().get("scratch_mib").is_none());
}

#[tokio::test]
async fn a_tool_s_run_as_and_shm_mib_round_trip_through_the_columns_get_and_list_and_are_omitted_when_absent() {
    let (pool, _c) = test_pool().await;
    let read_cols = || async {
        let cols: (Option<i32>, Option<i32>, Option<i32>) = sqlx::query_as(
            "SELECT run_as_uid, run_as_gid, shm_mib FROM tool_manifest WHERE name = 'chromium'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        cols
    };
    let mut m = a_tool("chromium", vec![]);
    m.run_as = Some(RunAs { uid: 1000, gid: 2000 });
    m.shm_mib = Some(512);
    put_tool(&pool, &m).await.unwrap();
    let got = get_tool(&pool, "chromium").await.unwrap().unwrap();
    assert_eq!(got.run_as, Some(RunAs { uid: 1000, gid: 2000 }));
    assert_eq!(got.shm_mib, Some(512));
    let v = serde_json::to_value(&got).unwrap();
    assert_eq!(v["run_as"], serde_json::json!({"uid": 1000, "gid": 2000}), "GET shows the manifest shape");
    assert_eq!(v["shm_mib"], 512);
    let cols = read_cols().await;
    assert_eq!(cols, (Some(1000), Some(2000), Some(512)));
    let listed = list_tools(&pool).await.unwrap();
    let l = listed.iter().find(|t| t.name == "chromium").unwrap();
    assert_eq!((l.run_as, l.shm_mib), (Some(RunAs { uid: 1000, gid: 2000 }), Some(512)));
    // Stored as submitted: no clamp in the registry (the ceiling is applied at dispatch).
    m.shm_mib = Some(65536);
    put_tool(&pool, &m).await.unwrap();
    assert_eq!(get_tool(&pool, "chromium").await.unwrap().unwrap().shm_mib, Some(65536));
    // Re-registering WITHOUT them clears the columns (the fields are the manifest's, not sticky), and GET omits the keys.
    put_tool(&pool, &a_tool("chromium", vec![])).await.unwrap();
    let cols = read_cols().await;
    assert_eq!(cols, (None, None, None));
    let got = get_tool(&pool, "chromium").await.unwrap().unwrap();
    assert_eq!((got.run_as, got.shm_mib), (None, None));
    let v = serde_json::to_value(&got).unwrap();
    assert!(v.get("run_as").is_none() && v.get("shm_mib").is_none());
}

/// Forgejo #18/#20 (migration 0040): a channel manifest with no `image` and
/// no `features` stores NULLs and reads them back as `None`.
#[tokio::test]
async fn channel_manifest_without_image_or_features_round_trips() {
    let (pool, _c) = test_pool().await;
    let m = ChannelManifest {
        image: None,
        features: None,
        ..a_channel("bare")
    };
    put_channel(&pool, &m).await.unwrap();
    let fetched = get_channel(&pool, "bare").await.unwrap().unwrap();
    assert_eq!(fetched, m);
    assert_eq!(fetched.image, None);
    assert_eq!(fetched.features, None);
}

/// Migration 0040 keeps the shape check on `image` when it is present.
#[tokio::test]
async fn channel_manifest_image_shape_is_still_checked_when_present() {
    let (pool, _c) = test_pool().await;
    let m = ChannelManifest {
        image: Some("ghcr.io/x:latest".to_string()),
        ..a_channel("badimg")
    };
    assert!(put_channel(&pool, &m).await.is_err());
}

/// Forgejo #5 (migration 0041): `ceiling_role` round-trips, an update
/// replaces it (including back to None), and the FK refuses an unknown role.
#[tokio::test]
async fn channel_instance_ceiling_role_round_trips_and_is_fk_checked() {
    let (pool, _c) = test_pool().await;
    seed_channel_manifest(&pool, "http").await;
    sqlx::query("INSERT INTO role (id, name) VALUES (gen_random_uuid(), 'my-cap')")
        .execute(&pool)
        .await
        .unwrap();
    let cfg = serde_json::json!({});
    put_channel_instance(
        &pool,
        "inst-cap",
        "http",
        &cfg,
        Some("my-cap"),
        None,
        None,
        None,
        None,
        GroupPolicy::DmOnly,
        &Default::default(),
        None,
    )
    .await
    .unwrap();
    let got = get_channel_instance(&pool, "inst-cap")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got.ceiling_role.as_deref(), Some("my-cap"));

    put_channel_instance(
        &pool,
        "inst-cap",
        "http",
        &cfg,
        None,
        None,
        None,
        None,
        None,
        GroupPolicy::DmOnly,
        &Default::default(),
        None,
    )
    .await
    .unwrap();
    let got = get_channel_instance(&pool, "inst-cap")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got.ceiling_role, None, "a PUT is a full replace");

    let err = put_channel_instance(
        &pool,
        "inst-bad",
        "http",
        &cfg,
        Some("no-such-role"),
        None,
        None,
        None,
        None,
        GroupPolicy::DmOnly,
        &Default::default(),
        None,
    )
    .await
    .unwrap_err();
    assert!(
        err.downcast_ref::<sqlx::Error>()
            .and_then(sqlx::Error::as_database_error)
            .map(|d| d.code().as_deref() == Some("23503"))
            .unwrap_or(false),
        "got: {err:#}"
    );
}

#[tokio::test]
async fn channel_instance_oidc_override_round_trips_and_clears() {
    let (pool, _c) = test_pool().await;
    seed_channel_manifest(&pool, "http").await;
    let o = serde_json::json!({"issuer":"https://i","audience":"a","jwks_url":"http://j"});
    put_channel_instance(
        &pool,
        "oidc-1",
        "http",
        &serde_json::json!({}),
        None,
        None,
        None,
        Some(&o),
        None,
        GroupPolicy::DmOnly,
        &Default::default(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        kubeclaw_store::registry::channel_instance_oidc(&pool, "oidc-1")
            .await
            .unwrap(),
        Some(o)
    );
    put_channel_instance(
        &pool,
        "oidc-1",
        "http",
        &serde_json::json!({}),
        None,
        None,
        None,
        None,
        None,
        GroupPolicy::DmOnly,
        &Default::default(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        kubeclaw_store::registry::channel_instance_oidc(&pool, "oidc-1")
            .await
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn other_override_issuers_lists_only_the_other_instances_overrides() {
    let (pool, _c) = test_pool().await;
    seed_channel_manifest(&pool, "http").await;
    for (id, issuer) in [("a", Some("https://a.example/")), ("b", Some("https://b.example")), ("c", None)] {
        let o = issuer.map(|i| serde_json::json!({"issuer": i, "audience": "x", "jwks_url": "http://j"}));
        put_channel_instance(
            &pool, id, "http", &serde_json::json!({}), None, None, None, o.as_ref(), None,
            GroupPolicy::DmOnly, &Default::default(), None,
        )
        .await
        .unwrap();
    }
    let mut got = kubeclaw_store::registry::other_override_issuers(&pool, "a").await.unwrap();
    got.sort();
    assert_eq!(got, vec!["https://b.example".to_string()]);
    let mut got = kubeclaw_store::registry::other_override_issuers(&pool, "c").await.unwrap();
    got.sort();
    assert_eq!(got, vec!["https://a.example/".to_string(), "https://b.example".to_string()]);
    assert!(kubeclaw_store::registry::other_override_issuers(&pool, "none")
        .await
        .unwrap()
        .len()
        == 2);
}

#[tokio::test]
async fn capability_user_credentials_round_trip_and_a_change_is_reported_and_resets_health() {
    let (pool, _c) = test_pool().await;
    let mut m = a_capability("ghcap");
    assert_eq!(
        put_capability(&pool, &m).await.unwrap(),
        PutOutcome::Created
    );
    assert!(get_capability(&pool, "ghcap")
        .await
        .unwrap()
        .unwrap()
        .user_credentials
        .is_empty());

    m.user_credentials = vec!["github".into(), "jira".into()];
    match put_capability(&pool, &m).await.unwrap() {
        PutOutcome::Updated {
            old_user_credentials,
            manifest_changed,
            ..
        } => {
            assert!(old_user_credentials.is_empty());
            assert!(
                manifest_changed,
                "a user_credentials change IS a manifest change (resets health)"
            );
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(
        get_capability(&pool, "ghcap")
            .await
            .unwrap()
            .unwrap()
            .user_credentials,
        vec!["github".to_string(), "jira".to_string()]
    );
    let rows = kubeclaw_store::capability::load_all_capability_manifests(&pool)
        .await
        .unwrap();
    assert_eq!(
        rows.iter()
            .find(|r| r.name == "ghcap")
            .unwrap()
            .user_credentials,
        vec!["github".to_string(), "jira".to_string()]
    );
    // Identical re-put: reported old set is the stored one, and nothing changed.
    match put_capability(&pool, &m).await.unwrap() {
        PutOutcome::Updated {
            old_user_credentials,
            manifest_changed,
            ..
        } => {
            assert_eq!(
                old_user_credentials,
                vec!["github".to_string(), "jira".to_string()]
            );
            assert!(!manifest_changed);
        }
        other => panic!("{other:?}"),
    }
}

/// Forgejo #122 #123: `hook_config` round trips, a change (and only a change, compared as JSONB so key order is moot) resets
/// health, and a stored row with out-of-range or malformed members reads leniently through both read paths.
#[tokio::test]
async fn capability_hook_config_round_trips_is_change_detected_as_jsonb_and_reads_leniently() {
    use kubeclaw_store::hook_names::HookKind;
    let (pool, _c) = test_pool().await;
    let mut m = a_capability("hookcap");
    assert_eq!(
        put_capability(&pool, &m).await.unwrap(),
        PutOutcome::Created
    );
    assert!(get_capability(&pool, "hookcap")
        .await
        .unwrap()
        .unwrap()
        .hook_config
        .is_empty());

    m.hook_config = serde_json::from_value(serde_json::json!({
        "kubeclaw.on_attachment": {"mime": ["image/*"]},
        "kubeclaw.on_turn_pre": {"budget_secs": 20}
    }))
    .unwrap();
    match put_capability(&pool, &m).await.unwrap() {
        PutOutcome::Updated {
            manifest_changed, ..
        } => assert!(manifest_changed, "a hook_config change resets health"),
        other => panic!("{other:?}"),
    }
    assert_eq!(
        get_capability(&pool, "hookcap")
            .await
            .unwrap()
            .unwrap()
            .hook_config,
        m.hook_config
    );
    // Identical re-put (BTreeMap order differs from the PUT body's key order; JSONB does not care): no change.
    match put_capability(&pool, &m).await.unwrap() {
        PutOutcome::Updated {
            manifest_changed,
            old_hook_config,
            ..
        } => {
            assert!(!manifest_changed);
            assert_eq!(
                old_hook_config, m.hook_config,
                "the previous hook_config comes back"
            );
        }
        other => panic!("{other:?}"),
    }
    m.hook_config =
        serde_json::from_value(serde_json::json!({"kubeclaw.on_turn_pre": {"include_text": true}}))
            .unwrap();
    assert!(matches!(
        put_capability(&pool, &m).await.unwrap(),
        PutOutcome::Updated { .. }
    ));
    let row = kubeclaw_store::capability::load_capability_manifest(&pool, "hookcap")
        .await
        .unwrap()
        .unwrap();
    assert!(row.hook_include_text(HookKind::OnTurnPre));
    assert!(!row.hook_include_text(HookKind::OnTurnPost));
    m.hook_config = serde_json::from_value(serde_json::json!({"kubeclaw/on_turn_reply": {"include_rich": true}})).unwrap();
    assert!(matches!(put_capability(&pool, &m).await.unwrap(), PutOutcome::Updated { manifest_changed: true, .. }), "turning include_rich on is a manifest change");
    let row = kubeclaw_store::capability::load_capability_manifest(&pool, "hookcap").await.unwrap().unwrap();
    assert!(row.hook_include_rich(HookKind::OnTurnReply));
    assert!(!row.hook_include_rich(HookKind::OnTurnPre));
    assert!(!row.hook_include_text(HookKind::OnTurnReply), "the two opt-ins are independent");
    m.hook_config = serde_json::from_value(serde_json::json!({
        "kubeclaw.on_attachment": {"mime": ["image/*"]},
        "kubeclaw.on_turn_pre": {"budget_secs": 20}
    }))
    .unwrap();
    put_capability(&pool, &m).await.unwrap();
    let row = kubeclaw_store::capability::load_capability_manifest(&pool, "hookcap")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        row.hook_budget(HookKind::OnTurnPre),
        std::time::Duration::from_secs(20)
    );
    assert_eq!(
        row.hook_mime_filter(HookKind::OnAttachment),
        Some(vec!["image/*".to_string()])
    );
    assert_eq!(
        row.hook_budget(HookKind::OnTurnPost),
        std::time::Duration::from_secs(10)
    );

    // A seeded row that skipped validation: clamp / ignore, never an error, on both read paths.
    sqlx::query("UPDATE capability_manifest SET hook_config = $1 WHERE name = 'hookcap'")
        .bind(serde_json::json!({
            "kubeclaw.on_turn_pre": {"budget_secs": 0},
            "kubeclaw/on_turn_post": {"budget_secs": 999},
            "kubeclaw.on_attachment": {"mime": ["IMAGE/PNG", "*/*", "text/*", "text/*"]},
            "kubeclaw.on_principal_erased": {"budget_secs": "soon"}
        }))
        .execute(&pool)
        .await
        .unwrap();
    let row = kubeclaw_store::capability::load_all_capability_manifests(&pool)
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.name == "hookcap")
        .unwrap();
    assert_eq!(
        row.hook_budget(HookKind::OnTurnPre),
        std::time::Duration::from_secs(1)
    );
    assert_eq!(
        row.hook_budget(HookKind::OnTurnPost),
        std::time::Duration::from_secs(120)
    );
    assert_eq!(
        row.hook_mime_filter(HookKind::OnAttachment),
        Some(vec!["text/*".to_string()])
    );
    assert!(get_capability(&pool, "hookcap").await.unwrap().is_some());
    sqlx::query("UPDATE capability_manifest SET hook_config = '[1]' WHERE name = 'hookcap'")
        .execute(&pool)
        .await
        .unwrap();
    let row = kubeclaw_store::capability::load_capability_manifest(&pool, "hookcap")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.hook_mime_filter(HookKind::OnAttachment), None);
}

#[tokio::test]
async fn channel_instance_system_prompt_round_trips_lists_and_clears_on_a_put_without_it() {
    use kubeclaw_store::registry::{channel_instance_system_prompt, list_channel_instances};
    let (pool, _c) = test_pool().await;
    seed_channel_manifest(&pool, "http").await;
    let cfg = serde_json::json!({});
    assert_eq!(
        channel_instance_system_prompt(&pool, "sp-1").await.unwrap(),
        None,
        "a missing instance reads None"
    );
    put_channel_instance(
        &pool,
        "sp-1",
        "http",
        &cfg,
        None,
        None,
        None,
        None,
        Some("be brief"),
        GroupPolicy::DmOnly,
        &Default::default(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        get_channel_instance(&pool, "sp-1")
            .await
            .unwrap()
            .unwrap()
            .system_prompt
            .as_deref(),
        Some("be brief")
    );
    assert_eq!(
        channel_instance_system_prompt(&pool, "sp-1")
            .await
            .unwrap()
            .as_deref(),
        Some("be brief")
    );
    let listed = list_channel_instances(&pool).await.unwrap();
    assert_eq!(
        listed
            .iter()
            .find(|i| i.id == "sp-1")
            .unwrap()
            .system_prompt
            .as_deref(),
        Some("be brief")
    );
    put_channel_instance(
        &pool,
        "sp-1",
        "http",
        &cfg,
        None,
        None,
        None,
        None,
        None,
        GroupPolicy::DmOnly,
        &Default::default(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        channel_instance_system_prompt(&pool, "sp-1").await.unwrap(),
        None,
        "a PUT omitting system_prompt clears it"
    );
    assert_eq!(
        get_channel_instance(&pool, "sp-1")
            .await
            .unwrap()
            .unwrap()
            .system_prompt,
        None
    );
}

#[test]
fn channel_instance_debug_never_prints_the_system_prompt() {
    use kubeclaw_store::registry::ChannelInstance;
    let mut ci = ChannelInstance {
        conversation_retention_days: None,
        id: "i".into(),
        type_: "http".into(),
        config: serde_json::json!({}),
        ceiling_role: None,
        verification_credential: None,
        verification_namespace: None,
        oidc: None,
        system_prompt: Some("top-secret-prompt".into()),
        group_policy: GroupPolicy::DmOnly,
        output: Default::default(),
    };
    let shown = format!("{ci:?}");
    assert!(!shown.contains("top-secret-prompt"), "{shown}");
    assert!(shown.contains("system_prompt: Some(\"<17 bytes>\")"), "{shown}");
    ci.system_prompt = None;
    assert!(format!("{ci:?}").contains("system_prompt: None"));
}

#[tokio::test]
async fn a_tool_s_reporting_flag_round_trips_through_the_folded_background_value_and_a_plain_declaration_serialises_as_before() {
    use kubeclaw_store::registry::{background_from_db, BackgroundDecl};
    use serde_json::json;
    let (pool, _c) = test_pool().await;
    let mut m = a_tool("scan_site", vec![]);
    m.background = Some(BackgroundDecl { deadline_seconds: 14400, reporting: true });
    put_tool(&pool, &m).await.unwrap();
    let want = Some(BackgroundDecl { deadline_seconds: 14400, reporting: true });
    assert_eq!(get_tool(&pool, "scan_site").await.unwrap().unwrap().background, want);
    assert_eq!(
        list_tools(&pool).await.unwrap().iter().find(|t| t.name == "scan_site").unwrap().background,
        want,
        "list reads the same folded column"
    );
    let col: bool = sqlx::query_scalar("SELECT background_reporting FROM tool_manifest WHERE name = 'scan_site'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(col);
    // Re-registering with reporting false clears it; without `background` clears both columns (never sticky).
    m.background = Some(BackgroundDecl { deadline_seconds: 14400, reporting: false });
    put_tool(&pool, &m).await.unwrap();
    assert_eq!(get_tool(&pool, "scan_site").await.unwrap().unwrap().background, m.background);
    m.background = None;
    put_tool(&pool, &m).await.unwrap();
    let (d, r): (Option<i32>, bool) = sqlx::query_as(
        "SELECT background_deadline_seconds, background_reporting FROM tool_manifest WHERE name = 'scan_site'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((d, r), (None, false));
    assert_eq!(get_tool(&pool, "scan_site").await.unwrap().unwrap().background, None);
    // Serialisation: a plain declaration is byte-identical to before; reporting appears only when true; unknown keys and a
    // non-boolean reporting are refused.
    assert_eq!(
        serde_json::to_value(BackgroundDecl { deadline_seconds: 60, reporting: false }).unwrap(),
        json!({"deadline_seconds": 60})
    );
    assert_eq!(
        serde_json::to_value(BackgroundDecl { deadline_seconds: 60, reporting: true }).unwrap(),
        json!({"deadline_seconds": 60, "reporting": true})
    );
    assert!(!serde_json::from_value::<BackgroundDecl>(json!({"deadline_seconds": 60})).unwrap().reporting);
    assert!(serde_json::from_value::<BackgroundDecl>(json!({"deadline_seconds": 60, "reporting": "x"})).is_err());
    assert!(serde_json::from_value::<BackgroundDecl>(json!({"deadline_seconds": 60, "x": 1})).is_err());
    // The folded value's reader: NULL, a plain value, reporting, and an out-of-range deadline (ignored, never "foreground by luck").
    assert_eq!(background_from_db("t", None), None);
    assert_eq!(
        background_from_db("t", Some(json!({"deadline_seconds": 30}))),
        Some(BackgroundDecl { deadline_seconds: 30, reporting: false })
    );
    assert_eq!(
        background_from_db("t", Some(json!({"deadline_seconds": 30, "reporting": true}))),
        Some(BackgroundDecl { deadline_seconds: 30, reporting: true })
    );
    assert_eq!(background_from_db("t", Some(json!({"deadline_seconds": -5, "reporting": true}))), None);
    assert_eq!(background_from_db("t", Some(json!({"reporting": true}))), None);
}

#[tokio::test]
async fn group_policy_defaults_to_dm_only_for_a_row_without_the_column() {
    let (pool, _c) = test_pool().await;
    seed_channel_manifest(&pool, "http").await;
    sqlx::query(
        "INSERT INTO channel_instance (id, type, config, credential_ref) VALUES ('gp-raw', 'http', '{}', $1)",
    )
    .bind(hash_credential("gp-raw-credential"))
    .execute(&pool)
        .await
        .unwrap();
    let got = get_channel_instance(&pool, "gp-raw")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got.group_policy, GroupPolicy::DmOnly);
}

#[tokio::test]
async fn group_policy_check_constraint_rejects_unknown_values() {
    let (pool, _c) = test_pool().await;
    seed_channel_manifest(&pool, "http").await;
    put_group_policy_instance(&pool, "gp-chk", GroupPolicy::DmOnly).await;
    let err = sqlx::query("UPDATE channel_instance SET group_policy = 'all' WHERE id = 'gp-chk'")
        .execute(&pool)
        .await;
    let code = err
        .as_ref()
        .err()
        .and_then(sqlx::Error::as_database_error)
        .and_then(|d| d.code().map(|c| c.to_string()));
    assert_eq!(code.as_deref(), Some("23514"), "expected check_violation, got {err:?}");
}

async fn put_group_policy_instance(
    pool: &PgPool,
    id: &str,
    group_policy: GroupPolicy,
) -> ChannelInstancePutOutcome {
    put_channel_instance(
        pool,
        id,
        "http",
        &serde_json::json!({}),
        None,
        None,
        None,
        None,
        None,
        group_policy,
        &Default::default(),
        None,
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn group_policy_is_stored_serialized_and_reports_the_previous_value() {
    let (pool, _c) = test_pool().await;
    seed_channel_manifest(&pool, "http").await;

    put_group_policy_instance(&pool, "gp-1", GroupPolicy::Members).await;
    let got = get_channel_instance(&pool, "gp-1").await.unwrap().unwrap();
    assert_eq!(got.group_policy, GroupPolicy::Members);
    assert!(serde_json::to_string(&got)
        .unwrap()
        .contains("\"group_policy\":\"members\""));
    assert!(format!("{got:?}").contains("group_policy: Members"));

    let second = put_group_policy_instance(&pool, "gp-1", GroupPolicy::Members).await;
    assert_eq!(
        second,
        ChannelInstancePutOutcome::Updated {
            previous_group_policy: GroupPolicy::Members,
            previous_output: Default::default(),
            previous_conversation_retention_days: None,
            previous_oidc: None,
            purged_group_memberships: 0,
        }
    );
    let third = put_group_policy_instance(&pool, "gp-1", GroupPolicy::DmOnly).await;
    assert_eq!(
        third,
        ChannelInstancePutOutcome::Updated {
            previous_group_policy: GroupPolicy::Members,
            previous_output: Default::default(),
            previous_conversation_retention_days: None,
            previous_oidc: None,
            purged_group_memberships: 0,
        }
    );
    let got = get_channel_instance(&pool, "gp-1").await.unwrap().unwrap();
    assert_eq!(got.group_policy, GroupPolicy::DmOnly);
    let listed = kubeclaw_store::registry::list_channel_instances(&pool)
        .await
        .unwrap();
    assert_eq!(listed[0].group_policy, GroupPolicy::DmOnly);
}

#[tokio::test]
async fn channel_group_policy_errs_for_a_missing_instance_and_reads_an_existing_one() {
    let (pool, _c) = test_pool().await;
    seed_channel_manifest(&pool, "http").await;
    assert!(channel_group_policy(&pool, "nope").await.is_err());
    put_group_policy_instance(&pool, "gp-2", GroupPolicy::Members).await;
    assert_eq!(
        channel_group_policy(&pool, "gp-2").await.unwrap(),
        GroupPolicy::Members
    );
}

/// docs/specs/2026-11-26-v2-exec-templates.md E2: `exec` is stored as submitted, read back by get and list, replaced by an update,
/// and a row without it reads back as `None` (a wrapper tool).
#[tokio::test]
async fn tool_exec_template_round_trips_and_a_wrapper_tool_has_none() {
    let (pool, _c) = test_pool().await;
    let mut m = a_tool("exec_tool", vec![]);
    let exec = serde_json::json!({"argv": ["/bin/echo", "{q}", {"if": "flag", "then": ["-v"]}], "output_max_bytes": 100});
    m.exec = Some(exec.clone());
    put_tool(&pool, &m).await.unwrap();
    put_tool(&pool, &a_tool("wrapper_tool", vec![])).await.unwrap();

    let got = get_tool(&pool, "exec_tool").await.unwrap().unwrap();
    assert_eq!(got.exec, Some(exec.clone()));
    assert_eq!(got, m);
    assert_eq!(get_tool(&pool, "wrapper_tool").await.unwrap().unwrap().exec, None);
    let listed = list_tools(&pool).await.unwrap();
    assert_eq!(listed.iter().find(|t| t.name == "exec_tool").unwrap().exec, Some(exec));
    assert_eq!(listed.iter().find(|t| t.name == "wrapper_tool").unwrap().exec, None);

    // serde: absent when None, present when Some
    assert!(serde_json::to_value(a_tool("w", vec![])).unwrap().get("exec").is_none());
    assert!(serde_json::to_value(&m).unwrap().get("exec").is_some());

    // an update replaces it, and an update without it clears it
    m.exec = Some(serde_json::json!({"argv": ["/bin/true"]}));
    put_tool(&pool, &m).await.unwrap();
    assert_eq!(get_tool(&pool, "exec_tool").await.unwrap().unwrap().exec, m.exec);
    m.exec = None;
    put_tool(&pool, &m).await.unwrap();
    assert_eq!(get_tool(&pool, "exec_tool").await.unwrap().unwrap().exec, None);
}


#[tokio::test]
async fn channel_instance_output_defaults_round_trips_and_reports_the_previous_value() {
    use kubeclaw_store::{channel_instance_output, OutputSettings, ReplyLevel, ToolLevel};
    let (pool, _c) = test_pool().await;
    seed_channel_manifest(&pool, "http").await;
    let put = |out: OutputSettings| {
        let pool = pool.clone();
        async move {
            put_channel_instance(
                &pool, "out-1", "http", &serde_json::json!({}), None, None, None, None, None, GroupPolicy::DmOnly, &out,
                None,
            )
            .await
            .unwrap()
        }
    };
    put(OutputSettings::default()).await;
    assert_eq!(channel_instance_output(&pool, "out-1").await.unwrap(), OutputSettings::default());
    let raw: serde_json::Value = sqlx::query_scalar("SELECT output FROM channel_instance WHERE id = 'out-1'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(raw["reply_max"], "narrated", "the full resolved object is stored");
    let custom = OutputSettings {
        reply_max: ReplyLevel::Final,
        reply_default: ReplyLevel::Summary,
        tool_activity_max: ToolLevel::Detail,
        detail_in_groups: true,
        thinking_max: kubeclaw_store::ThinkingLevel::Stream,
        thinking_in_groups: true,
        activity_detail: true,
        activity_members: true,
    };
    let outcome = put(custom).await;
    assert_eq!(
        outcome,
        ChannelInstancePutOutcome::Updated {
            previous_group_policy: GroupPolicy::DmOnly,
            previous_output: OutputSettings::default(),
            previous_conversation_retention_days: None,
            previous_oidc: None,
            purged_group_memberships: 0,
        }
    );
    assert_eq!(channel_instance_output(&pool, "out-1").await.unwrap(), custom);
    let got = get_channel_instance(&pool, "out-1").await.unwrap().unwrap();
    assert_eq!(got.output, custom);
    assert_eq!(serde_json::to_value(&got).unwrap()["output"]["tool_activity_max"], "detail");
    assert_eq!(
        put(OutputSettings::default()).await,
        ChannelInstancePutOutcome::Updated { previous_group_policy: GroupPolicy::DmOnly, previous_output: custom, previous_conversation_retention_days: None, previous_oidc: None, purged_group_memberships: 0 }
    );
    // a missing instance reads as the defaults; an unparseable stored value fails closed
    assert_eq!(channel_instance_output(&pool, "nope").await.unwrap(), OutputSettings::default());
    sqlx::query("UPDATE channel_instance SET output = '{\"reply_max\": \"everything\"}' WHERE id = 'out-1'")
        .execute(&pool)
        .await
        .unwrap();
    let closed = channel_instance_output(&pool, "out-1").await.unwrap();
    assert_eq!((closed.reply_max, closed.reply_default), (ReplyLevel::Summary, ReplyLevel::Summary));
}
