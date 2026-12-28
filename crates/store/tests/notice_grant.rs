//! Notice grants (docs/specs/2026-12-27-v2-capability-notices.md 4.1, 4.2): one row per pair, classification, the
//! per-pair lock, expiry on the database clock, revoke and its audit rows, and the erasure deletes.
use kubeclaw_store::notice_grant::{self as ng, GrantKind};
use kubeclaw_test_support::fixtures::insert_user;
use sqlx::PgPool;
use uuid::Uuid;

async fn world() -> (PgPool, kubeclaw_test_support::Guard, Uuid, Uuid) {
    let (pool, g) = kubeclaw_test_support::fresh_db_with(
        sqlx::postgres::PgPoolOptions::new().max_connections(8),
    )
    .await;
    let alice = insert_user(&pool, "alice", None, "active").await;
    let bob = insert_user(&pool, "bob", None, "active").await;
    (pool, g, alice, bob)
}

async fn rows(pool: &PgPool, p: Uuid) -> Vec<(String, String, String)> {
    sqlx::query_as("SELECT capability, channel_instance, conversation_ref FROM notice_grant WHERE principal = $1 ORDER BY capability")
        .bind(p)
        .fetch_all(pool)
        .await
        .unwrap()
}

/// Put a row straight into the table, expiring `secs` seconds from now (negative: already expired).
async fn raw(pool: &PgPool, p: Uuid, cap: &str, inst: &str, rf: &str, secs: i64) {
    sqlx::query(
        "INSERT INTO notice_grant (principal, capability, channel_instance, conversation_ref, created_at, expires_at) \
         VALUES ($1, $2, $3, $4, now() - interval '200 days', now() + make_interval(secs => $5))",
    )
    .bind(p)
    .bind(cap)
    .bind(inst)
    .bind(rf)
    .bind(secs as f64)
    .execute(pool)
    .await
    .unwrap();
}

async fn audit(pool: &PgPool, p: Uuid) -> Vec<(String, String, String, String, Option<String>)> {
    sqlx::query_as(
        "SELECT verb, resource, verdict, reason, via FROM authz_audit WHERE principal = $1 ORDER BY resource, id",
    )
    .bind(p)
    .fetch_all(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn one_row_per_pair_and_a_regrant_replaces_it() {
    let (pool, _g, alice, bob) = world().await;
    ng::grant(&pool, alice, "echo", "c1", "r1").await.unwrap();
    ng::grant(&pool, alice, "echo", "c2", "r2").await.unwrap();
    assert_eq!(
        rows(&pool, alice).await,
        [("echo".into(), "c2".into(), "r2".into())]
    );
    ng::grant(&pool, alice, "other", "c1", "r1").await.unwrap();
    ng::grant(&pool, bob, "echo", "c9", "r9").await.unwrap();
    assert_eq!(
        rows(&pool, alice).await.len(),
        2,
        "another capability is a separate row"
    );
    assert_eq!(
        rows(&pool, bob).await,
        [("echo".into(), "c9".into(), "r9".into())],
        "another user is untouched"
    );
}

#[tokio::test]
async fn classification_is_new_renewed_or_moved() {
    let (pool, _g, alice, _) = world().await;
    let (k, exp) = ng::grant(&pool, alice, "echo", "c1", "r1").await.unwrap();
    assert_eq!(k, GrantKind::New);
    let secs: f64 =
        sqlx::query_scalar("SELECT extract(epoch FROM ($1::timestamptz - now()))::float8")
            .bind(exp)
            .fetch_one(&pool)
            .await
            .unwrap();
    let ninety = 90.0 * 86400.0;
    assert!(
        (ninety - 60.0..=ninety).contains(&secs),
        "90 days from the database clock: {secs}"
    );
    assert_eq!(
        ng::grant(&pool, alice, "echo", "c1", "r1").await.unwrap().0,
        GrantKind::Renewed
    );
    assert_eq!(
        ng::grant(&pool, alice, "echo", "c1", "r2").await.unwrap().0,
        GrantKind::Moved
    );
    assert_eq!(
        ng::grant(&pool, alice, "echo", "c2", "r2").await.unwrap().0,
        GrantKind::Moved
    );
    sqlx::query("UPDATE notice_grant SET expires_at = now() - interval '1 second', created_at = now() - interval '1 day'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        ng::grant(&pool, alice, "echo", "c2", "r2").await.unwrap().0,
        GrantKind::New,
        "an expired row is as absent"
    );
}

#[tokio::test]
async fn renewal_restarts_created_at_and_expiry() {
    let (pool, _g, alice, _) = world().await;
    raw(&pool, alice, "echo", "c1", "r1", 3600).await;
    let (k, _) = ng::grant(&pool, alice, "echo", "c1", "r1").await.unwrap();
    assert_eq!(k, GrantKind::Renewed);
    let age: f64 = sqlx::query_scalar(
        "SELECT extract(epoch FROM now() - created_at)::float8 FROM notice_grant",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(age < 60.0, "created_at restarts on renewal: {age}");
    let left: f64 = sqlx::query_scalar(
        "SELECT extract(epoch FROM expires_at - now())::float8 FROM notice_grant",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(left > 89.0 * 86400.0, "{left}");
}

#[tokio::test]
async fn concurrent_grants_for_one_pair_leave_one_row() {
    let (pool, _g, alice, _) = world().await;
    for i in 0..40 {
        sqlx::query("DELETE FROM notice_grant")
            .execute(&pool)
            .await
            .unwrap();
        let (a, b) = (pool.clone(), pool.clone());
        let t1 = tokio::spawn(async move { ng::grant(&a, alice, "echo", "c1", "room-a").await });
        let t2 = tokio::spawn(async move { ng::grant(&b, alice, "echo", "c1", "room-b").await });
        let (r1, r2) = (t1.await.unwrap(), t2.await.unwrap());
        let (k1, k2) = (r1.expect("first grant").0, r2.expect("second grant").0);
        let got = rows(&pool, alice).await;
        assert_eq!(got.len(), 1, "iteration {i}: {got:?}");
        assert!(got[0].2 == "room-a" || got[0].2 == "room-b", "{got:?}");
        // Serialised: one saw no row, the other saw the first one's row and moved it.
        let mut ks = [k1, k2].map(|k| k == GrantKind::New);
        ks.sort();
        assert_eq!(
            ks,
            [false, true],
            "iteration {i}: exactly one grant saw an empty pair ({k1:?}, {k2:?})"
        );
        let n: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM authz_audit WHERE principal = $1 AND reason = 'notice_granted'",
        )
        .bind(alice)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(n, 2 * (i + 1), "one audit row per successful grant");
    }
}

#[tokio::test]
async fn expiry_makes_a_row_absent_everywhere_and_the_prune_deletes_it() {
    let (pool, _g, alice, bob) = world().await;
    raw(&pool, alice, "gone", "c1", "r1", -1).await;
    raw(&pool, alice, "now", "c1", "r1", 0).await;
    raw(&pool, alice, "live", "c1", "r1", 3600).await;
    raw(&pool, bob, "gone", "c1", "r1", -5).await;
    let mut conn = pool.acquire().await.unwrap();
    let list = ng::list_active(&pool, alice).await.unwrap();
    assert_eq!(
        list.iter()
            .map(|g| g.capability.as_str())
            .collect::<Vec<_>>(),
        ["live"]
    );
    for cap in ["gone", "now"] {
        assert_eq!(
            ng::active_destination(&mut conn, alice, cap).await.unwrap(),
            None,
            "{cap}"
        );
        assert!(
            !ng::matches(&mut conn, alice, cap, "c1", "r1")
                .await
                .unwrap(),
            "{cap}"
        );
    }
    assert_eq!(
        ng::active_destination(&mut conn, alice, "live")
            .await
            .unwrap(),
        Some(("c1".into(), "r1".into()))
    );
    assert!(ng::matches(&mut conn, alice, "live", "c1", "r1")
        .await
        .unwrap());
    assert!(
        !ng::matches(&mut conn, alice, "live", "c1", "other")
            .await
            .unwrap(),
        "another conversation does not match"
    );
    assert!(
        !ng::matches(&mut conn, alice, "live", "c2", "r1")
            .await
            .unwrap(),
        "another instance does not match"
    );
    drop(conn);
    assert_eq!(ng::prune_expired(&pool).await.unwrap(), 3);
    assert_eq!(
        rows(&pool, alice).await.len(),
        1,
        "only the active row is left"
    );
    assert_eq!(ng::prune_expired(&pool).await.unwrap(), 0);
}

#[tokio::test]
async fn revoke_deletes_and_returns_only_active_names() {
    let (pool, _g, alice, bob) = world().await;
    raw(&pool, alice, "a_live", "c1", "r1", 3600).await;
    raw(&pool, alice, "b_dead", "c1", "r1", -1).await;
    raw(&pool, alice, "c_live", "c2", "r2", 3600).await;
    raw(&pool, bob, "a_live", "c1", "r1", 3600).await;
    // One: only that capability, and an absent or expired pair says nothing.
    assert!(ng::revoke(&pool, alice, Some("zzz"), "self")
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        ng::revoke(&pool, alice, Some("a_live"), "self")
            .await
            .unwrap(),
        ["a_live"]
    );
    assert_eq!(rows(&pool, alice).await.len(), 2);
    assert!(
        ng::revoke(&pool, alice, Some("b_dead"), "self")
            .await
            .unwrap()
            .is_empty(),
        "an expired row is deleted silently"
    );
    assert_eq!(rows(&pool, alice).await.len(), 1);
    // All.
    raw(&pool, alice, "d_dead", "c1", "r1", -10).await;
    assert_eq!(
        ng::revoke(&pool, alice, None, "self").await.unwrap(),
        ["c_live"]
    );
    assert!(rows(&pool, alice).await.is_empty());
    assert_eq!(
        rows(&pool, bob).await.len(),
        1,
        "another user's row is untouched"
    );
    let a = audit(&pool, alice).await;
    let want = |c: &str| {
        (
            "invoke".to_string(),
            format!("notice-grant:{c}"),
            "allow".to_string(),
            "notice_revoked".to_string(),
            Some("self".to_string()),
        )
    };
    assert_eq!(
        a,
        [want("a_live"), want("c_live")],
        "one audit row per ACTIVE row, none for expired ones"
    );
    assert!(audit(&pool, bob).await.is_empty());
}

#[tokio::test]
async fn list_is_active_rows_in_name_order() {
    let (pool, _g, alice, _) = world().await;
    for (c, secs) in [("zeta", 100), ("alpha", 200), ("mid", -3), ("beta", 300)] {
        raw(&pool, alice, c, "c1", "r1", secs).await;
    }
    let l = ng::list_active(&pool, alice).await.unwrap();
    assert_eq!(
        l.iter().map(|g| g.capability.as_str()).collect::<Vec<_>>(),
        ["alpha", "beta", "zeta"]
    );
    assert_eq!(
        (
            l[0].channel_instance.as_str(),
            l[0].conversation_ref.as_str()
        ),
        ("c1", "r1")
    );
}

#[tokio::test]
async fn grant_writes_an_audit_row_with_invoke_verb_and_via_self_and_no_text() {
    let (pool, _g, alice, _) = world().await;
    ng::grant(&pool, alice, "echo", "c1", "secret-room-ref")
        .await
        .unwrap();
    let a = audit(&pool, alice).await;
    assert_eq!(
        a,
        [(
            "invoke".to_string(),
            "notice-grant:echo".to_string(),
            "allow".to_string(),
            "notice_granted".to_string(),
            Some("self".to_string())
        )]
    );
    let blob: String = sqlx::query_scalar(
        "SELECT coalesce(string_agg(authz_audit::text, ' '), '') FROM authz_audit",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(
        !blob.contains("secret-room-ref"),
        "no audit row carries the destination: {blob}"
    );
}

#[tokio::test]
async fn delete_for_conversation_leaves_other_destinations() {
    let (pool, _g, alice, bob) = world().await;
    raw(&pool, alice, "echo", "c1", "r1", 3600).await;
    raw(&pool, alice, "other", "c1", "r2", 3600).await;
    raw(&pool, bob, "echo", "c1", "r1", 3600).await;
    raw(&pool, bob, "other", "c2", "r1", 3600).await;
    let mut conn = pool.acquire().await.unwrap();
    assert_eq!(
        ng::delete_for_conversation(&mut conn, "c1", "r1")
            .await
            .unwrap(),
        2
    );
    drop(conn);
    assert_eq!(
        rows(&pool, alice).await,
        [("other".into(), "c1".into(), "r2".into())]
    );
    assert_eq!(
        rows(&pool, bob).await,
        [("other".into(), "c2".into(), "r1".into())]
    );
}

#[tokio::test]
async fn delete_for_principal_and_for_capability() {
    let (pool, _g, alice, bob) = world().await;
    raw(&pool, alice, "echo", "c1", "r1", 3600).await;
    raw(&pool, alice, "other", "c1", "r1", 3600).await;
    raw(&pool, bob, "echo", "c1", "r1", 3600).await;
    let mut conn = pool.acquire().await.unwrap();
    assert_eq!(
        ng::delete_for_capability(&mut conn, "echo").await.unwrap(),
        2
    );
    assert_eq!(
        rows(&pool, alice).await,
        [("other".into(), "c1".into(), "r1".into())]
    );
    assert!(rows(&pool, bob).await.is_empty());
    raw(&pool, bob, "other", "c1", "r1", 3600).await;
    assert_eq!(ng::delete_for_principal(&mut conn, alice).await.unwrap(), 1);
    drop(conn);
    assert!(rows(&pool, alice).await.is_empty());
    assert_eq!(
        rows(&pool, bob).await.len(),
        1,
        "another user's row is untouched"
    );
}

#[tokio::test]
async fn a_row_expiring_at_exactly_now_is_not_active() {
    let (pool, _g, alice, _) = world().await;
    // Inside one transaction `now()` is fixed, so a row that expires at `now()` expires exactly at the reading clock.
    let mut tx = pool.begin().await.unwrap();
    sqlx::query(
        "INSERT INTO notice_grant (principal, capability, channel_instance, conversation_ref, created_at, expires_at) \
         VALUES ($1, 'echo', 'c1', 'r1', now() - interval '1 day', now())",
    )
    .bind(alice)
    .execute(&mut *tx)
    .await
    .unwrap();
    assert_eq!(
        ng::active_destination(&mut tx, alice, "echo")
            .await
            .unwrap(),
        None
    );
    assert!(!ng::matches(&mut tx, alice, "echo", "c1", "r1")
        .await
        .unwrap());
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM notice_grant WHERE expires_at > now()")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    assert_eq!(n, 0);
    tx.rollback().await.unwrap();
}

#[tokio::test]
async fn capability_delete_removes_the_capabilitys_grants_in_its_transaction() {
    use kubeclaw_store::registry::{delete_capability, get_capability, put_capability};
    let (pool, _g, alice, bob) = world().await;
    let manifest = |name: &str| kubeclaw_store::registry::CapabilityManifest {
        upstream: None,
        tools: None,
        approval_tools: Vec::new(),
        parallel_tools: Vec::new(),
        uses: Default::default(),
        name: name.to_string(),
        image: format!("ghcr.io/kubeclaw/{name}@sha256:{}", "a".repeat(64)),
        endpoint: format!("http://{name}:8080/mcp"),
        credentials: vec![],
        user_credentials: Vec::new(),
        hooks: vec![],
        hook_config: Default::default(),
        identity_claims: None,
        workload: None,
        tool_timeouts: Default::default(),
    };
    put_capability(&pool, &manifest("echo")).await.unwrap();
    put_capability(&pool, &manifest("scan")).await.unwrap();
    for p in [alice, bob] {
        ng::grant(&pool, p, "echo", "c1", "r1").await.unwrap();
    }
    ng::grant(&pool, alice, "scan", "c1", "r1").await.unwrap();
    assert!(delete_capability(&pool, "echo").await.unwrap());
    assert!(get_capability(&pool, "echo").await.unwrap().is_none());
    assert_eq!(
        rows(&pool, alice).await,
        [("scan".into(), "c1".into(), "r1".into())],
        "another capability's grants stay"
    );
    assert!(rows(&pool, bob).await.is_empty());
    // Re-registered under the same name: it starts with no grants.
    put_capability(&pool, &manifest("echo")).await.unwrap();
    assert!(!rows(&pool, alice).await.iter().any(|r| r.0 == "echo"));
    // A name with no manifest row: nothing to delete, yet its grants go.
    ng::grant(&pool, alice, "ghost", "c1", "r1").await.unwrap();
    assert!(!delete_capability(&pool, "ghost").await.unwrap());
    assert!(!rows(&pool, alice).await.iter().any(|r| r.0 == "ghost"));
}

#[tokio::test]
async fn grant_writes_nothing_for_a_principal_that_is_not_active() {
    let (pool, _g, alice, _) = world().await;
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(alice)
        .execute(&pool)
        .await
        .unwrap();
    for who in [alice, Uuid::new_v4()] {
        let err = ng::grant(&pool, who, "echo", "c1", "r1").await.unwrap_err();
        assert!(
            err.downcast_ref::<ng::PrincipalInactive>().is_some(),
            "{err:#}"
        );
        assert!(rows(&pool, who).await.is_empty());
        assert!(audit(&pool, who).await.is_empty());
    }
}

#[tokio::test]
async fn list_active_returns_created_at_and_renewal_moves_it() {
    let (pool, _g, alice, _) = world().await;
    raw(&pool, alice, "old", "c1", "r1", 3600).await;
    ng::grant(&pool, alice, "new", "c1", "r1").await.unwrap();
    let known: chrono::DateTime<chrono::Utc> = sqlx::query_scalar(
        "SELECT created_at FROM notice_grant WHERE principal = $1 AND capability = 'old'",
    )
    .bind(alice)
    .fetch_one(&pool)
    .await
    .unwrap();
    let list = ng::list_active(&pool, alice).await.unwrap();
    assert_eq!(list[1].capability, "old");
    assert_eq!(
        list[1].created_at, known,
        "the stored value is returned verbatim"
    );
    let first = list[0].created_at;
    assert_eq!(
        list[0].expires_at - first,
        chrono::Duration::days(ng::NOTICE_GRANT_DAYS)
    );
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    ng::grant(&pool, alice, "new", "c1", "r1").await.unwrap();
    let again = &ng::list_active(&pool, alice).await.unwrap()[0];
    assert!(again.created_at > first, "a renewal moves created_at");
    assert_eq!(
        again.expires_at - again.created_at,
        chrono::Duration::days(ng::NOTICE_GRANT_DAYS)
    );
}

#[tokio::test]
async fn revoke_writes_the_given_via_once_per_active_row() {
    let (pool, _g, alice, bob) = world().await;
    raw(&pool, alice, "a_live", "c1", "r1", 3600).await;
    raw(&pool, alice, "b_dead", "c1", "r1", -1).await;
    raw(&pool, alice, "c_live", "c2", "r2", 3600).await;
    raw(&pool, bob, "a_live", "c1", "r1", 3600).await;
    assert_eq!(
        ng::revoke(&pool, alice, None, "api").await.unwrap(),
        ["a_live", "c_live"]
    );
    let a = audit(&pool, alice).await;
    assert_eq!(a.len(), 2);
    for (row, cap) in a.iter().zip(["a_live", "c_live"]) {
        assert_eq!(row.0, "invoke");
        assert_eq!(row.1, format!("notice-grant:{cap}"));
        assert_eq!(row.2, "allow");
        assert_eq!(row.3, "notice_revoked");
        assert_eq!(row.4.as_deref(), Some("api"));
    }
    assert!(audit(&pool, bob).await.is_empty());
    assert_eq!(rows(&pool, bob).await.len(), 1, "another user is untouched");
}

#[tokio::test]
async fn revoke_of_an_expired_or_missing_row_writes_no_audit_row() {
    let (pool, _g, alice, bob) = world().await;
    raw(&pool, alice, "dead", "c1", "r1", -1).await;
    raw(&pool, alice, "other", "c1", "r1", 3600).await;
    assert!(ng::revoke(&pool, alice, Some("dead"), "api")
        .await
        .unwrap()
        .is_empty());
    assert!(ng::revoke(&pool, alice, Some("missing"), "api")
        .await
        .unwrap()
        .is_empty());
    assert!(audit(&pool, alice).await.is_empty());
    assert_eq!(
        rows(&pool, alice).await.len(),
        1,
        "the expired row is gone, the other stays"
    );
    assert!(audit(&pool, bob).await.is_empty());
}

#[tokio::test]
async fn chat_via_is_still_self() {
    let (pool, _g, alice, _) = world().await;
    raw(&pool, alice, "echo", "c1", "r1", 3600).await;
    ng::revoke(&pool, alice, Some("echo"), "self")
        .await
        .unwrap();
    let a = audit(&pool, alice).await;
    assert_eq!(a.len(), 1);
    assert_eq!(a[0].4.as_deref(), Some("self"));
}

#[tokio::test]
async fn a_concurrent_grant_and_api_revoke_leave_zero_or_one_row() {
    let (pool, _g, alice, _) = world().await;
    let mut non_empty: i64 = 0;
    for _ in 0..25 {
        let (p1, p2) = (pool.clone(), pool.clone());
        let g = tokio::spawn(async move { ng::grant(&p1, alice, "echo", "c1", "r1").await });
        let r = tokio::spawn(async move { ng::revoke(&p2, alice, Some("echo"), "api").await });
        g.await.unwrap().unwrap();
        let revoked = r.await.unwrap().unwrap();
        assert!(revoked.len() <= 1);
        non_empty += revoked.len() as i64;
        assert!(rows(&pool, alice).await.len() <= 1);
        ng::revoke(&pool, alice, None, "self").await.unwrap();
    }
    let api: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM authz_audit WHERE principal = $1 AND reason = 'notice_revoked' AND via = 'api'",
    )
    .bind(alice)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        api, non_empty,
        "one api audit row for each revoke that removed an active row, and none otherwise"
    );
}
