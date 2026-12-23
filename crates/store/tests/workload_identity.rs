//! G6a store behaviour (docs/specs/2026-10-07-v2-workload-identity.md §6, §9): the workload pair, the principal that
//! `put_capability` creates, the epoch bump on a pair change, the unique-pair error and the exchange mapping query.
use kubeclaw_store::audit::{insert_exchange_audit, list_authz_audit};
use kubeclaw_store::identity::{self, create_service_principal};
use kubeclaw_store::registry::{
    self, put_capability, valid_workload_namespace, valid_workload_service_account,
    workload_change_requires_epoch_bump, workload_mapping, CapabilityManifest, PutOutcome,
    WorkloadDecl, WorkloadTaken,
};
use sqlx::PgPool;
use std::sync::Arc;

async fn test_pool() -> (PgPool, kubeclaw_test_support::Guard) {
    kubeclaw_test_support::fresh_db().await
}

fn wl(ns: &str, sa: &str) -> WorkloadDecl {
    WorkloadDecl {
        namespace: ns.to_string(),
        service_account: sa.to_string(),
    }
}

fn cap(name: &str, workload: Option<WorkloadDecl>) -> CapabilityManifest {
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
        workload,
        tool_timeouts: Default::default(),
    }
}

async fn epoch(pool: &PgPool, name: &str) -> Option<i32> {
    sqlx::query_scalar(r#"SELECT token_epoch FROM "user" WHERE username = $1"#)
        .bind(format!("svc:{name}"))
        .fetch_optional(pool)
        .await
        .unwrap()
}

#[test]
fn workload_change_requires_epoch_bump_table() {
    let a = wl("ns", "sa");
    let b = wl("ns", "other");
    assert!(
        !workload_change_requires_epoch_bump(None, None),
        "absent -> absent"
    );
    assert!(
        workload_change_requires_epoch_bump(None, Some(&a)),
        "absent -> set"
    );
    assert!(
        !workload_change_requires_epoch_bump(Some(&a), Some(&a.clone())),
        "set -> same"
    );
    assert!(
        workload_change_requires_epoch_bump(Some(&a), Some(&b)),
        "set -> other"
    );
    assert!(
        workload_change_requires_epoch_bump(Some(&a), None),
        "set -> absent"
    );
    assert!(
        workload_change_requires_epoch_bump(Some(&a), Some(&wl("ns2", "sa"))),
        "namespace alone changes"
    );
}

#[test]
fn workload_name_validators_match_kubernetes_dns1123() {
    let (n63, n64, s253, s254) = (
        "a".repeat(63),
        "a".repeat(64),
        "a".repeat(253),
        "a".repeat(254),
    );
    for ok in ["a", "0", "a-b", "9ns", n63.as_str()] {
        assert!(valid_workload_namespace(ok), "{ok}");
    }
    for bad in [
        "",
        "A",
        "-a",
        "a-",
        "a.b",
        "a_b",
        "a:b",
        "a b",
        "ns\n",
        "é",
        n64.as_str(),
    ] {
        assert!(!valid_workload_namespace(bad), "{bad:?}");
    }
    for ok in ["a", "a.b", "a-b.c", "0.1", s253.as_str()] {
        assert!(valid_workload_service_account(ok), "{ok}");
    }
    for bad in [
        "",
        ".a",
        "a.",
        "a..b",
        "-a",
        "a.-b",
        "a/b",
        "a:b",
        "A",
        "sa\n",
        s254.as_str(),
    ] {
        assert!(!valid_workload_service_account(bad), "{bad:?}");
    }
}

#[tokio::test]
async fn a_workload_manifest_round_trips_and_creates_its_principal_in_the_same_transaction() {
    let (pool, _c) = test_pool().await;
    let m = cap("docs_index", Some(wl("acme-docs", "docs-index")));
    assert_eq!(
        put_capability(&pool, &m).await.unwrap(),
        PutOutcome::Created
    );
    assert_eq!(
        registry::get_capability(&pool, "docs_index")
            .await
            .unwrap()
            .unwrap(),
        m
    );
    assert_eq!(
        registry::list_capabilities(&pool).await.unwrap(),
        vec![m.clone()]
    );
    // The principal exists: active, kind service, epoch 0, no role binding.
    assert_eq!(
        identity::service_principal_status(&pool, "docs_index")
            .await
            .unwrap()
            .as_deref(),
        Some("active")
    );
    assert_eq!(epoch(&pool, "docs_index").await, Some(0));
    let bindings: i64 = sqlx::query_scalar(
        r#"SELECT count(*) FROM role_binding WHERE subject_kind = 'user' AND subject_id = (SELECT id::text FROM "user" WHERE username = 'svc:docs_index')"#,
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(bindings, 0);
    // An identical re-put changes nothing (same principal row, same epoch).
    let id_before = create_service_principal(&pool, "docs_index")
        .await
        .unwrap()
        .id;
    assert!(matches!(
        put_capability(&pool, &m).await.unwrap(),
        PutOutcome::Updated { .. }
    ));
    assert_eq!(epoch(&pool, "docs_index").await, Some(0));
    assert_eq!(
        create_service_principal(&pool, "docs_index")
            .await
            .unwrap()
            .id,
        id_before
    );
    // Control: a legacy manifest (no workload) creates NO principal.
    put_capability(&pool, &cap("legacy", None)).await.unwrap();
    assert_eq!(epoch(&pool, "legacy").await, None);
    assert_eq!(
        registry::get_capability(&pool, "legacy")
            .await
            .unwrap()
            .unwrap()
            .workload,
        None
    );
}

#[tokio::test]
async fn epoch_bumps_exactly_when_the_pair_changes() {
    let (pool, _c) = test_pool().await;
    // A legacy capability that already has a principal (a hand-minted service token exists).
    put_capability(&pool, &cap("rag", None)).await.unwrap();
    create_service_principal(&pool, "rag").await.unwrap();
    assert_eq!(epoch(&pool, "rag").await, Some(0));
    put_capability(&pool, &cap("rag", None)).await.unwrap();
    assert_eq!(
        epoch(&pool, "rag").await,
        Some(0),
        "absent -> absent: no bump"
    );
    put_capability(&pool, &cap("rag", Some(wl("ns1", "sa1"))))
        .await
        .unwrap();
    assert_eq!(
        epoch(&pool, "rag").await,
        Some(1),
        "absent -> set revokes manually minted tokens (clarification (d))"
    );
    put_capability(&pool, &cap("rag", Some(wl("ns1", "sa1"))))
        .await
        .unwrap();
    assert_eq!(
        epoch(&pool, "rag").await,
        Some(1),
        "set -> same: an idempotent re-put does not log pods out"
    );
    let mut changed_uses = cap("rag", Some(wl("ns1", "sa1")));
    changed_uses.uses.llm = true;
    changed_uses.endpoint = "http://rag2.ns1.svc.cluster.local/mcp".into();
    put_capability(&pool, &changed_uses).await.unwrap();
    assert_eq!(
        epoch(&pool, "rag").await,
        Some(1),
        "changing uses/endpoint with the same pair does not bump"
    );
    put_capability(&pool, &cap("rag", Some(wl("ns1", "sa2"))))
        .await
        .unwrap();
    assert_eq!(epoch(&pool, "rag").await, Some(2), "set -> other");
    put_capability(&pool, &cap("rag", None)).await.unwrap();
    assert_eq!(epoch(&pool, "rag").await, Some(3), "set -> absent (SD6)");
    assert_eq!(
        registry::get_capability(&pool, "rag")
            .await
            .unwrap()
            .unwrap()
            .workload,
        None,
        "put is a FULL replace"
    );
    // absent -> set where the principal does not exist yet: created at epoch 0, not bumped.
    put_capability(&pool, &cap("fresh", Some(wl("ns9", "sa9"))))
        .await
        .unwrap();
    assert_eq!(epoch(&pool, "fresh").await, Some(0));
    // A DISABLED principal stays disabled across a put (SD8).
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE username = 'svc:fresh'"#)
        .execute(&pool)
        .await
        .unwrap();
    put_capability(&pool, &cap("fresh", Some(wl("ns9", "sa9"))))
        .await
        .unwrap();
    assert_eq!(
        identity::service_principal_status(&pool, "fresh")
            .await
            .unwrap()
            .as_deref(),
        Some("disabled")
    );
}

#[tokio::test]
async fn a_second_capability_cannot_claim_a_taken_pair_and_leaves_no_trace() {
    let (pool, _c) = test_pool().await;
    let first = cap("first", Some(wl("acme", "shared")));
    put_capability(&pool, &first).await.unwrap();
    let err = put_capability(&pool, &cap("second", Some(wl("acme", "shared"))))
        .await
        .unwrap_err();
    assert!(err.downcast_ref::<WorkloadTaken>().is_some(), "{err:?}");
    assert!(
        registry::get_capability(&pool, "second")
            .await
            .unwrap()
            .is_none(),
        "the manifest was rolled back"
    );
    assert_eq!(
        epoch(&pool, "second").await,
        None,
        "and so was its principal"
    );
    assert_eq!(
        registry::get_capability(&pool, "first")
            .await
            .unwrap()
            .unwrap(),
        first,
        "the first is untouched"
    );
    // Re-putting the FIRST under its own pair is not a conflict (positive control), nor is another pair.
    put_capability(&pool, &first).await.unwrap();
    put_capability(&pool, &cap("second", Some(wl("acme", "mine"))))
        .await
        .unwrap();
    // Moving `second` onto the first's pair is refused and leaves `second` on its old pair.
    let err = put_capability(&pool, &cap("second", Some(wl("acme", "shared"))))
        .await
        .unwrap_err();
    assert!(err.downcast_ref::<WorkloadTaken>().is_some());
    assert_eq!(
        registry::get_capability(&pool, "second")
            .await
            .unwrap()
            .unwrap()
            .workload,
        Some(wl("acme", "mine"))
    );
    // Deleting the owner frees the pair.
    assert!(registry::delete_capability(&pool, "first").await.unwrap());
    put_capability(&pool, &cap("second", Some(wl("acme", "shared"))))
        .await
        .unwrap();
}

#[tokio::test]
async fn put_returns_the_principal_id_only_for_a_workload_and_legacy_puts_ignore_the_name_shape() {
    let (pool, _c) = test_pool().await;
    // A workload put returns the id of the principal it created / found, and a re-put returns the SAME id.
    let m = cap("docs_index", Some(wl("acme-docs", "docs-index")));
    let (outcome, id) = registry::put_capability_with_principal(&pool, &m)
        .await
        .unwrap();
    assert_eq!(outcome, PutOutcome::Created);
    let id = id.expect("a workload put returns its principal");
    assert_eq!(
        id,
        create_service_principal(&pool, "docs_index")
            .await
            .unwrap()
            .id
    );
    let (_, again) = registry::put_capability_with_principal(&pool, &m)
        .await
        .unwrap();
    assert_eq!(again, Some(id));
    // A legacy (workload-less) put returns None and never builds a service username, so a name that is not a valid
    // `svc:` shape (hyphen, capital) still registers.
    let (outcome, none) = registry::put_capability_with_principal(&pool, &cap("Legacy-Name", None))
        .await
        .unwrap();
    assert_eq!((outcome, none), (PutOutcome::Created, None));
    // Positive control: the same shape WITH a workload is refused (the service-principal grammar still applies).
    assert!(
        put_capability(&pool, &cap("Legacy-Name2", Some(wl("acme", "x"))))
            .await
            .is_err()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sixteen_concurrent_puts_of_one_pair_yield_one_winner() {
    // Size the pool explicitly: fewer than 16 connections would serialise the racers and prove nothing.
    let (pool, _c) = kubeclaw_test_support::fresh_db_with(
        sqlx::postgres::PgPoolOptions::new().max_connections(20),
    )
    .await;
    assert!(pool.options().get_max_connections() >= 16);
    let barrier = Arc::new(tokio::sync::Barrier::new(16));
    let mut handles = Vec::new();
    for i in 0..16 {
        let (pool, barrier) = (pool.clone(), barrier.clone());
        handles.push(tokio::spawn(async move {
            let m = cap(&format!("racer_{i}"), Some(wl("acme", "contended")));
            barrier.wait().await;
            put_capability(&pool, &m).await
        }));
    }
    let (mut won, mut taken, mut other) = (0, 0, 0);
    for h in handles {
        match h.await.unwrap() {
            Ok(_) => won += 1,
            Err(e) if e.downcast_ref::<WorkloadTaken>().is_some() => taken += 1,
            Err(e) => {
                eprintln!("unexpected: {e:?}");
                other += 1
            }
        }
    }
    assert_eq!((won, taken, other), (1, 15, 0));
    let rows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM capability_manifest WHERE workload_namespace = 'acme' AND workload_service_account = 'contended'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(rows, 1);
    let principals: i64 =
        sqlx::query_scalar(r#"SELECT count(*) FROM "user" WHERE username LIKE 'svc:racer_%'"#)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        principals, 1,
        "only the winner's principal exists: the losers' transactions rolled back"
    );
}

#[tokio::test]
async fn workload_mapping_reports_the_capability_its_principal_status_and_epoch() {
    let (pool, _c) = test_pool().await;
    assert!(
        workload_mapping(&pool, "acme", "sa")
            .await
            .unwrap()
            .is_empty(),
        "unregistered"
    );
    let mut docs = cap("docs", Some(wl("acme", "sa")));
    docs.credentials = vec!["b".to_string(), "a".to_string()];
    put_capability(&pool, &docs).await.unwrap();
    let rows = workload_mapping(&pool, "acme", "sa").await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].capability, "docs");
    assert_eq!(rows[0].status.as_deref(), Some("active"));
    assert_eq!(rows[0].token_epoch, Some(0));
    assert!(rows[0].principal.is_some());
    assert_eq!(
        rows[0].credentials,
        vec!["b".to_string(), "a".to_string()],
        "the manifest's credentials come from the SAME query, as stored (the plan sorts them)"
    );
    assert!(
        workload_mapping(&pool, "acme", "other")
            .await
            .unwrap()
            .is_empty(),
        "the pair, not the namespace"
    );
    assert!(workload_mapping(&pool, "other", "sa")
        .await
        .unwrap()
        .is_empty());
    // Disabled and missing principals are reported, not hidden.
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE username = 'svc:docs'"#)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        workload_mapping(&pool, "acme", "sa").await.unwrap()[0]
            .status
            .as_deref(),
        Some("disabled")
    );
    sqlx::query(r#"DELETE FROM "user" WHERE username = 'svc:docs'"#)
        .execute(&pool)
        .await
        .unwrap();
    let rows = workload_mapping(&pool, "acme", "sa").await.unwrap();
    assert_eq!(
        (rows.len(), rows[0].principal, rows[0].status.clone()),
        (1, None, None)
    );
    // An operator who drops the unique index can create an ambiguity: the query returns 2 rows (LIMIT 2).
    sqlx::query("DROP INDEX capability_manifest_workload_idx")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks, workload_namespace, workload_service_account) \
         VALUES ('dup', $1, 'http://dup.acme.svc.cluster.local/mcp', '{}', '{}', 'acme', 'sa')",
    )
    .bind(format!("registry.example/dup@sha256:{}", "0".repeat(64)))
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(
        workload_mapping(&pool, "acme", "sa").await.unwrap().len(),
        2
    );
}

#[tokio::test]
async fn an_exchange_audit_row_accepts_a_null_principal_and_a_null_via() {
    let (pool, _c) = test_pool().await;
    insert_exchange_audit(
        &pool,
        None,
        "service-token:unknown",
        "deny",
        "precheck_malformed",
        None,
    )
    .await
    .unwrap();
    let id: uuid::Uuid =
        sqlx::query_scalar(r#"INSERT INTO "user" (username) VALUES ('u') RETURNING id"#)
            .fetch_one(&pool)
            .await
            .unwrap();
    insert_exchange_audit(
        &pool,
        Some(id),
        "service-token:docs",
        "allow",
        "exchanged",
        Some("workload:acme/sa"),
    )
    .await
    .unwrap();
    let denied = list_authz_audit(
        &pool,
        None,
        Some("deny"),
        Some("service-token:unknown"),
        None,
        None,
        None,
        10,
    )
    .await
    .unwrap();
    assert_eq!(denied.len(), 1);
    assert_eq!(
        (denied[0].principal_username.clone(), denied[0].via.clone()),
        (None, None)
    );
    assert_eq!(denied[0].reason, "precheck_malformed");
    assert_eq!(denied[0].verb, "invoke");
    let allowed = list_authz_audit(
        &pool,
        Some(id),
        Some("allow"),
        Some("service-token:docs"),
        None,
        None,
        None,
        10,
    )
    .await
    .unwrap();
    assert_eq!(allowed.len(), 1);
    assert_eq!(allowed[0].via.as_deref(), Some("workload:acme/sa"));
    assert_eq!(allowed[0].principal_username.as_deref(), Some("u"));
}
