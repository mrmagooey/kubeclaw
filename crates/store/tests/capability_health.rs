//! G6c capability health store (docs/specs/2026-10-08-v2-capability-health.md section 4): one row per capability, idempotent
//! ordered upserts, cascade on delete, a closed `last_error` vocabulary enforced by the database.
use chrono::{DateTime, Duration, SubsecRound, Utc};
use kubeclaw_store::capability_health::{self as health, HealthRow, Upserted};
use kubeclaw_store::registry::{
    self, put_capability, CapabilityManifest, PutOutcome, WorkloadDecl,
};
use sqlx::PgPool;

async fn test_pool() -> (PgPool, kubeclaw_test_support::Guard) {
    kubeclaw_test_support::fresh_db().await
}

fn cap(name: &str) -> CapabilityManifest {
    CapabilityManifest {
        upstream: None,
        tools: None,
        approval_tools: Vec::new(),
        parallel_tools: Vec::new(),
        name: name.to_string(),
        image: format!("registry.example/{name}@sha256:{}", "0".repeat(64)),
        endpoint: format!("http://{name}.acme.svc.cluster.local:8080/mcp"),
        credentials: vec![],
        user_credentials: Vec::new(),
        hooks: vec![],
        hook_config: Default::default(),
        uses: Default::default(),
        identity_claims: None,
        workload: None,
        tool_timeouts: Default::default(),
    }
}

/// Postgres stores microseconds; truncate so equality assertions are exact.
fn now() -> DateTime<Utc> {
    Utc::now().trunc_subsecs(6)
}

fn row(name: &str, status: &str, failures: i32, updated_at: DateTime<Utc>) -> HealthRow {
    HealthRow {
        seq: 1,
        writer: None,
        name: name.to_string(),
        status: status.to_string(),
        consecutive_failures: failures,
        last_ok_at: Some(updated_at),
        last_checked_at: Some(updated_at),
        last_error: Some("http_503".to_string()),
        updated_at,
    }
}

#[tokio::test]
async fn upsert_inserts_then_updates_and_every_reader_sees_it() {
    let (pool, _c) = test_pool().await;
    put_capability(&pool, &cap("docs")).await.unwrap();
    assert!(
        health::get(&pool, "docs").await.unwrap().is_none(),
        "no row means unknown"
    );
    let t0 = now();
    let first = row("docs", "degraded", 1, t0);
    assert_eq!(
        health::upsert(&pool, &first).await.unwrap(),
        Upserted::Written
    );
    assert_eq!(
        health::get(&pool, "docs").await.unwrap(),
        Some(first.clone())
    );
    let second = HealthRow {
        status: "unreachable".into(),
        consecutive_failures: 3,
        last_error: None,
        ..row("docs", "x", 0, t0 + Duration::seconds(5))
    };
    assert_eq!(
        health::upsert(&pool, &second).await.unwrap(),
        Upserted::Written
    );
    let all = health::load_all(&pool).await.unwrap();
    assert_eq!(
        all,
        vec![second.clone()],
        "an update replaces the row, it does not add one"
    );
    assert_eq!(
        health::list_by_name(&pool).await.unwrap().get("docs"),
        Some(&second)
    );
    assert!(health::delete(&pool, "docs").await.unwrap());
    assert!(
        !health::delete(&pool, "docs").await.unwrap(),
        "a second delete finds nothing"
    );
}

#[tokio::test]
async fn upsert_for_a_missing_capability_writes_nothing_and_reports_not_written() {
    let (pool, _c) = test_pool().await;
    // Positive control: the same row for a registered capability is written.
    put_capability(&pool, &cap("present")).await.unwrap();
    let t = now();
    assert_eq!(
        health::upsert(&pool, &row("present", "healthy", 0, t))
            .await
            .unwrap(),
        Upserted::Written
    );
    // The capability was deleted (or never existed): no row, no error, and NOT the FK-race path (the EXISTS guard answered).
    assert_eq!(
        health::upsert(&pool, &row("ghost", "healthy", 0, t))
            .await
            .unwrap(),
        Upserted::NotWritten
    );
    assert!(health::get(&pool, "ghost").await.unwrap().is_none());
}

#[tokio::test]
async fn a_lower_seq_never_overwrites_a_higher_one_whatever_the_timestamps_say() {
    let (pool, _c) = test_pool().await;
    put_capability(&pool, &cap("docs")).await.unwrap();
    let t = now();
    let newer = HealthRow {
        seq: 5,
        ..row("docs", "unreachable", 3, t)
    };
    assert_eq!(
        health::upsert(&pool, &newer).await.unwrap(),
        Upserted::Written
    );
    // A spawned write that lost the race arrives late carrying an OLDER sequence number (SD6, Correction C2) ...
    let older = HealthRow {
        seq: 4,
        ..row("docs", "healthy", 0, t - Duration::seconds(30))
    };
    assert_eq!(
        health::upsert(&pool, &older).await.unwrap(),
        Upserted::NotWritten
    );
    // ... and so does one whose wall time is LATER or EQUAL (timestamps can tie after microsecond truncation, so they must
    // not decide): the lower seq still loses.
    let lower_but_later = HealthRow {
        seq: 4,
        ..row("docs", "healthy", 0, t + Duration::seconds(30))
    };
    assert_eq!(
        health::upsert(&pool, &lower_but_later).await.unwrap(),
        Upserted::NotWritten
    );
    let lower_same_instant = HealthRow {
        seq: 4,
        ..row("docs", "healthy", 0, t)
    };
    assert_eq!(
        health::upsert(&pool, &lower_same_instant).await.unwrap(),
        Upserted::NotWritten
    );
    assert_eq!(
        health::get(&pool, "docs").await.unwrap(),
        Some(newer.clone())
    );
    // Positive controls: an equal seq (an idempotent re-run) and a higher seq with an EARLIER wall time both replace it.
    let same_seq = HealthRow {
        status: "degraded".into(),
        consecutive_failures: 1,
        ..row("docs", "x", 0, t)
    };
    let same_seq = HealthRow { seq: 5, ..same_seq };
    assert_eq!(
        health::upsert(&pool, &same_seq).await.unwrap(),
        Upserted::Written
    );
    assert_eq!(
        health::get(&pool, "docs").await.unwrap().unwrap().status,
        "degraded"
    );
    let higher_but_earlier = HealthRow {
        seq: 6,
        ..row("docs", "healthy", 0, t - Duration::seconds(60))
    };
    assert_eq!(
        health::upsert(&pool, &higher_but_earlier).await.unwrap(),
        Upserted::Written
    );
    assert_eq!(
        health::get(&pool, "docs").await.unwrap().unwrap().status,
        "healthy"
    );
}

#[tokio::test]
async fn deleting_the_capability_cascades_the_health_row() {
    let (pool, _c) = test_pool().await;
    put_capability(&pool, &cap("docs")).await.unwrap();
    put_capability(&pool, &cap("other")).await.unwrap();
    let t = now();
    health::upsert(&pool, &row("docs", "healthy", 0, t))
        .await
        .unwrap();
    health::upsert(&pool, &row("other", "healthy", 0, t))
        .await
        .unwrap();
    assert!(registry::delete_capability(&pool, "docs").await.unwrap());
    let names: Vec<String> = health::load_all(&pool)
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.name)
        .collect();
    assert_eq!(
        names,
        vec!["other".to_string()],
        "only the deleted capability's row went with it"
    );
}

#[tokio::test]
async fn the_database_refuses_anything_outside_the_last_error_and_status_vocabulary() {
    let (pool, _c) = test_pool().await;
    put_capability(&pool, &cap("docs")).await.unwrap();
    let t = now();
    for good in [
        "http_503",
        "connect_refused",
        "tls",
        "dns",
        "timeout",
        "connection",
        "invalid_response",
        "mcp_error",
        "error",
    ] {
        let r = HealthRow {
            last_error: Some(good.to_string()),
            ..row("docs", "degraded", 1, t)
        };
        assert_eq!(
            health::upsert(&pool, &r).await.unwrap(),
            Upserted::Written,
            "{good} is in the vocabulary"
        );
    }
    let too_long = "a".repeat(257);
    for bad in [
        "http://user:s3cret@host:8080/mcp?token=abc",
        "Connect Refused",
        "http_503 ",
        "a-b",
        "",
        &too_long,
    ] {
        let r = HealthRow {
            last_error: Some(bad.to_string()),
            ..row("docs", "degraded", 1, t + Duration::seconds(1))
        };
        assert!(
            health::upsert(&pool, &r).await.is_err(),
            "{bad:?} must be refused by the CHECK constraint"
        );
    }
    let bad_status = HealthRow {
        status: "healthy-ish".into(),
        ..row("docs", "x", 0, t + Duration::seconds(1))
    };
    assert!(
        health::upsert(&pool, &bad_status).await.is_err(),
        "an unknown status is refused"
    );
    let negative = row("docs", "degraded", -1, t + Duration::seconds(1));
    assert!(
        health::upsert(&pool, &negative).await.is_err(),
        "a negative failure count is refused"
    );
    // A NULL last_error is fine (a healthy capability).
    let ok = HealthRow {
        last_error: None,
        ..row("docs", "healthy", 0, t + Duration::seconds(2))
    };
    assert_eq!(health::upsert(&pool, &ok).await.unwrap(), Upserted::Written);
}

#[tokio::test]
async fn a_changed_manifest_deletes_the_health_row_in_the_same_transaction_and_an_identical_put_does_not(
) {
    let (pool, _c) = test_pool().await;
    let created = put_capability(&pool, &cap("docs")).await.unwrap();
    assert_eq!(created, PutOutcome::Created);
    let seed_row = || async {
        health::upsert(&pool, &row("docs", "unreachable", 3, now()))
            .await
            .unwrap();
    };
    seed_row().await;

    // Identical re-PUT (the idempotent helm re-apply): NOT a change, the row survives (SD12).
    match put_capability(&pool, &cap("docs")).await.unwrap() {
        PutOutcome::Updated {
            manifest_changed, ..
        } => assert!(!manifest_changed),
        other => panic!("{other:?}"),
    }
    assert!(
        health::get(&pool, "docs").await.unwrap().is_some(),
        "an identical put must not reset"
    );

    // Each of these changes the manifest and must clear the row; the row is re-seeded between them.
    let mut endpoint = cap("docs");
    endpoint.endpoint = "http://elsewhere.acme.svc.cluster.local:8080/mcp".into();
    let mut hooks = cap("docs");
    hooks.hooks = vec!["kubeclaw/on_turn_pre".into()];
    let mut workload = cap("docs");
    workload.workload = Some(WorkloadDecl {
        namespace: "acme-docs".into(),
        service_account: "docs".into(),
    });
    let mut workload_only = workload.clone();
    workload_only.workload = Some(WorkloadDecl {
        namespace: "acme-docs".into(),
        service_account: "docs-2".into(),
    });
    for (what, m) in [
        ("endpoint", endpoint),
        ("hooks", hooks),
        ("workload added", workload),
        ("workload only", workload_only),
    ] {
        seed_row().await;
        match put_capability(&pool, &m).await.unwrap() {
            PutOutcome::Updated {
                manifest_changed, ..
            } => assert!(manifest_changed, "{what}"),
            other => panic!("{what}: {other:?}"),
        }
        assert!(
            health::get(&pool, "docs").await.unwrap().is_none(),
            "{what}: the same transaction deleted the row"
        );
    }
}

/// The remaining manifest columns each count as a change (image, credentials, the jsonb `uses`, the nullable jsonb
/// `identity_claims` in both NULL directions), and re-sending the same values is still NOT a change.
#[tokio::test]
async fn every_remaining_manifest_column_counts_as_a_change_including_jsonb_and_null() {
    use kubeclaw_store::registry::IdentityClaimsDecl;
    let (pool, _c) = test_pool().await;
    put_capability(&pool, &cap("docs")).await.unwrap();
    let mut image = cap("docs");
    image.image = format!("registry.example/docs@sha256:{}", "1".repeat(64));
    let mut credentials = cap("docs");
    credentials.credentials = vec!["db".into()];
    let mut uses = cap("docs");
    uses.uses.llm = true;
    let mut claims_set = cap("docs");
    claims_set.identity_claims = Some(IdentityClaimsDecl {
        username: true,
        ..Default::default()
    });
    let mut claims_other = claims_set.clone();
    claims_other.identity_claims = Some(IdentityClaimsDecl {
        email: true,
        ..Default::default()
    });
    // Order matters: each step changes relative to the PREVIOUS stored row.
    for (what, m, want) in [
        ("image", image.clone(), true),
        ("image resent", image, false),
        ("credentials", credentials.clone(), true),
        ("credentials resent", credentials, false),
        ("uses", uses.clone(), true),
        ("uses resent", uses, false),
        ("identity_claims NULL -> set", claims_set.clone(), true),
        ("identity_claims resent", claims_set, false),
        ("identity_claims set -> other", claims_other.clone(), true),
        ("identity_claims other -> NULL", cap("docs"), true),
        ("identity_claims NULL resent", cap("docs"), false),
    ] {
        health::upsert(&pool, &row("docs", "unreachable", 3, now()))
            .await
            .unwrap();
        match put_capability(&pool, &m).await.unwrap() {
            PutOutcome::Updated {
                manifest_changed, ..
            } => assert_eq!(manifest_changed, want, "{what}"),
            other => panic!("{what}: {other:?}"),
        }
        assert_eq!(
            health::get(&pool, "docs").await.unwrap().is_none(),
            want,
            "{what}: the health row is cleared exactly when the manifest changed"
        );
    }
}

/// Deterministic FK race: connection A deletes the capability and holds the transaction open; the upsert's `EXISTS` guard
/// still sees the row (MVCC), so it reaches the INSERT and blocks on the foreign-key check's lock of the deleted row. We wait
/// until Postgres says so (a `Lock` wait on that statement), then commit: the insert fails with 23503 on the
/// `capability_health_name_fkey` constraint, reported as `ForeignKeyRace`, and no row exists.
#[tokio::test]
async fn an_upsert_racing_a_delete_reports_foreign_key_race_and_leaves_no_row() {
    let (pool, _c) = test_pool().await;
    put_capability(&pool, &cap("racy")).await.unwrap();
    let mut deleter = pool.acquire().await.unwrap();
    sqlx::query("BEGIN").execute(&mut *deleter).await.unwrap();
    sqlx::query("DELETE FROM capability_manifest WHERE name = 'racy'")
        .execute(&mut *deleter)
        .await
        .unwrap();
    let upsert = {
        let pool = pool.clone();
        let r = row("racy", "healthy", 0, now());
        tokio::spawn(async move { health::upsert(&pool, &r).await })
    };
    let mut waited = false;
    for _ in 0..1000 {
        let blocked: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity WHERE wait_event_type = 'Lock' AND query LIKE 'INSERT INTO capability_health%'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        if blocked == 1 {
            waited = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(waited, "the upsert never blocked on the delete's lock");
    sqlx::query("COMMIT").execute(&mut *deleter).await.unwrap();
    assert_eq!(
        upsert.await.unwrap().unwrap(),
        Upserted::ForeignKeyRace,
        "the delete landed between the guard and the insert"
    );
    assert!(health::get(&pool, "racy").await.unwrap().is_none());
}

fn by(writer: Option<uuid::Uuid>, seq: i64, status: &str, t: DateTime<Utc>) -> HealthRow {
    HealthRow {
        seq,
        writer,
        ..row("docs", status, 0, t)
    }
}

#[tokio::test]
async fn a_write_from_a_new_writer_is_accepted_whatever_its_seq() {
    let (pool, _c) = test_pool().await;
    put_capability(&pool, &cap("docs")).await.unwrap();
    let (a, b) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
    let t = now();
    health::upsert(&pool, &by(Some(a), 500, "unreachable", t))
        .await
        .unwrap();
    assert_eq!(
        health::upsert(&pool, &by(Some(b), 1, "healthy", t))
            .await
            .unwrap(),
        Upserted::Written
    );
    let got = health::get(&pool, "docs").await.unwrap().unwrap();
    assert_eq!(
        (got.status.as_str(), got.writer, got.seq),
        ("healthy", Some(b), 1)
    );
}

#[tokio::test]
async fn a_stale_write_of_the_same_writer_is_still_refused() {
    let (pool, _c) = test_pool().await;
    put_capability(&pool, &cap("docs")).await.unwrap();
    let a = uuid::Uuid::new_v4();
    let t = now();
    health::upsert(&pool, &by(Some(a), 5, "unreachable", t))
        .await
        .unwrap();
    assert_eq!(
        health::upsert(&pool, &by(Some(a), 4, "healthy", t))
            .await
            .unwrap(),
        Upserted::NotWritten
    );
    assert_eq!(
        health::get(&pool, "docs").await.unwrap().unwrap().status,
        "unreachable"
    );
}

#[tokio::test]
async fn a_row_without_a_writer_is_overwritten_by_any_writer() {
    let (pool, _c) = test_pool().await;
    put_capability(&pool, &cap("docs")).await.unwrap();
    let t = now();
    health::upsert(&pool, &by(None, 500, "unreachable", t))
        .await
        .unwrap();
    let a = uuid::Uuid::new_v4();
    assert_eq!(
        health::upsert(&pool, &by(Some(a), 1, "healthy", t))
            .await
            .unwrap(),
        Upserted::Written
    );
    assert_eq!(
        health::get(&pool, "docs").await.unwrap().unwrap().writer,
        Some(a)
    );
}

#[tokio::test]
async fn two_null_writers_keep_the_seq_rule() {
    let (pool, _c) = test_pool().await;
    put_capability(&pool, &cap("docs")).await.unwrap();
    let t = now();
    health::upsert(&pool, &by(None, 5, "unreachable", t))
        .await
        .unwrap();
    assert_eq!(
        health::upsert(&pool, &by(None, 4, "healthy", t))
            .await
            .unwrap(),
        Upserted::NotWritten
    );
    assert_eq!(
        health::upsert(&pool, &by(None, 5, "degraded", t))
            .await
            .unwrap(),
        Upserted::Written
    );
}
