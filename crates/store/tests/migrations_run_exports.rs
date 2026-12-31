//! Migration 0133 (docs/specs/2026-12-30-v2-run-file-export.md 8.5): `run_export`, `warm_sandbox.moving_until`, `sandbox_manifest.export`.
use sqlx::PgPool;
use uuid::Uuid;

async fn pool() -> (PgPool, kubeclaw_test_support::Guard) {
    kubeclaw_test_support::fresh_db().await
}

/// The columns a case varies; the rest are fixed.
#[derive(Default)]
struct Case<'a> {
    anchor_task: Option<Uuid>,
    anchor_turn: Option<&'a str>,
    capability: Option<&'a str>,
    run_id: Option<Uuid>,
    sha: Option<Vec<u8>>,
}

async fn insert(pool: &PgPool, c: Case<'_>, state: &str, key: &str) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO run_export (id, anchor_task, anchor_turn, capability, principal, run_id, sandbox, path, size, sha256, object_key, state, committed_at) \
         VALUES (gen_random_uuid(), $1, $2, $3, $4, $5, 'box', 'a.txt', 1, $6, $7, $8, CASE WHEN $8 = 'ready' THEN now() END)",
    )
    .bind(c.anchor_task)
    .bind(c.anchor_turn)
    .bind(c.capability)
    .bind(Uuid::new_v4())
    .bind(c.run_id)
    .bind(c.sha)
    .bind(key)
    .bind(state)
    .execute(pool)
    .await
    .map(|_| ())
}

fn check_violation(r: Result<(), sqlx::Error>) -> bool {
    r.err()
        .and_then(|e| {
            e.as_database_error()
                .and_then(|d| d.code().map(|c| c.to_string()))
        })
        .as_deref()
        == Some("23514")
}

#[tokio::test]
async fn the_migration_file_is_0133_and_applied() {
    let (pool, _g) = pool().await;
    let desc: Option<String> =
        sqlx::query_scalar("SELECT description FROM _sqlx_migrations WHERE version = 133")
            .fetch_optional(&pool)
            .await
            .unwrap();
    assert_eq!(desc.as_deref(), Some("run exports"));
    assert!(std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("migrations/0133_run_exports.sql")
        .is_file());
}

#[tokio::test]
async fn run_export_checks_hold() {
    let (pool, _g) = pool().await;
    let t = Some(Uuid::new_v4());
    let turn = Some("turn-1");
    // Exactly one anchor.
    assert!(check_violation(
        insert(
            &pool,
            Case {
                anchor_task: t,
                anchor_turn: turn,
                ..Default::default()
            },
            "uploading",
            "k1"
        )
        .await
    ));
    assert!(check_violation(
        insert(&pool, Case::default(), "uploading", "k2").await
    ));
    // A turn anchor carries no capability and no run id.
    assert!(check_violation(
        insert(
            &pool,
            Case {
                anchor_turn: turn,
                capability: Some("echo"),
                ..Default::default()
            },
            "uploading",
            "k3"
        )
        .await
    ));
    assert!(check_violation(
        insert(
            &pool,
            Case {
                anchor_turn: turn,
                run_id: Some(Uuid::new_v4()),
                ..Default::default()
            },
            "uploading",
            "k4"
        )
        .await
    ));
    // `ready` needs a digest and a commit time; the digest is exactly 32 bytes.
    assert!(check_violation(
        insert(
            &pool,
            Case {
                anchor_task: t,
                ..Default::default()
            },
            "ready",
            "k5"
        )
        .await
    ));
    assert!(check_violation(
        insert(
            &pool,
            Case {
                anchor_task: t,
                sha: Some(vec![0; 31]),
                ..Default::default()
            },
            "uploading",
            "k6"
        )
        .await
    ));
    assert!(check_violation(
        insert(
            &pool,
            Case {
                anchor_task: t,
                ..Default::default()
            },
            "nonsense",
            "k7"
        )
        .await
    ));
    // Valid shapes.
    insert(
        &pool,
        Case {
            anchor_task: t,
            capability: Some("echo"),
            sha: Some(vec![0; 32]),
            ..Default::default()
        },
        "ready",
        "k8",
    )
    .await
    .unwrap();
    insert(
        &pool,
        Case {
            anchor_turn: turn,
            ..Default::default()
        },
        "uploading",
        "k9",
    )
    .await
    .unwrap();
    // object_key is unique.
    let dup = insert(
        &pool,
        Case {
            anchor_task: t,
            ..Default::default()
        },
        "uploading",
        "k8",
    )
    .await;
    assert_eq!(
        dup.err()
            .and_then(|e| e
                .as_database_error()
                .and_then(|d| d.code().map(|c| c.to_string())))
            .as_deref(),
        Some("23505")
    );
}

#[tokio::test]
async fn the_new_columns_default_as_specified() {
    let (pool, _g) = pool().await;
    let export_default: String = sqlx::query_scalar(
        "SELECT column_default FROM information_schema.columns WHERE table_name = 'sandbox_manifest' AND column_name = 'export'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(export_default, "true");
    let nullable: String = sqlx::query_scalar(
        "SELECT is_nullable FROM information_schema.columns WHERE table_name = 'warm_sandbox' AND column_name = 'moving_until'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(nullable, "YES");
}

#[tokio::test]
async fn the_audit_verbs_admit_write_and_delete() {
    let (pool, _g) = pool().await;
    let audit = |verb: &'static str| {
        let pool = pool.clone();
        async move {
            sqlx::query("INSERT INTO authz_audit (principal, verb, resource, verdict, reason) VALUES ($1, $2, 'export:x', 'allow', '{}')")
                .bind(Uuid::new_v4())
                .bind(verb)
                .execute(&pool)
                .await
                .map(|_| ())
        }
    };
    for verb in ["invoke", "read", "admin", "write", "delete"] {
        audit(verb).await.unwrap();
    }
    assert!(check_violation(audit("erase").await));
}
