//! `approval_request` store (docs/specs/2026-11-20-v2-structured-approvals.md sections 3 and 4.1).

use chrono::{DateTime, Duration, Utc};
use kubeclaw_store::approval_request::{self as ar, ApprovalAudit, NewApproval};
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

async fn user(pool: &PgPool, name: &str) -> Uuid {
    sqlx::query_scalar(r#"INSERT INTO "user" (username) VALUES ($1) RETURNING id"#)
        .bind(name)
        .fetch_one(pool)
        .await
        .unwrap()
}

fn new_approval(principal: Uuid, tool: &str) -> NewApproval {
    NewApproval {
        id: Uuid::new_v4(),
        principal,
        turn_id: "turn-1".into(),
        channel_instance: "chan-1".into(),
        conversation_ref: "conv-1".into(),
        tool: tool.into(),
        source: json!({"kind": "capability", "capability": "mail"}),
        reasons: json!([{"kind": "approval_tools"}]),
        rewritten_by: Some("redactor".into()),
        arguments_sha256: "ab".repeat(32),
        rationale: None,
        expires_at: Utc::now() + Duration::minutes(5),
        required_resources: None,
        channel_code_hash: None,
        owner_subject: None,
    }
}

/// Moves a row's timestamps so ordering and pruning tests do not depend on the wall clock.
async fn backdate(pool: &PgPool, id: Uuid, created: DateTime<Utc>, decided: Option<DateTime<Utc>>) {
    sqlx::query("UPDATE approval_request SET created_at = $2, decided_at = $3 WHERE id = $1")
        .bind(id)
        .bind(created)
        .bind(decided)
        .execute(pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn insert_then_get_round_trips() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let u = user(&pool, "alice").await;
    let a = new_approval(u, "mail__send");
    ar::insert(&pool, &a).await.unwrap();
    let row = ar::get(&pool, a.id).await.unwrap().expect("row");
    assert_eq!(row.id, a.id);
    assert_eq!(row.principal, u);
    assert_eq!(row.username.as_deref(), Some("alice"));
    assert_eq!(row.turn_id, "turn-1");
    assert_eq!(row.channel_instance, "chan-1");
    assert_eq!(row.conversation_ref, "conv-1");
    assert_eq!(row.tool, "mail__send");
    assert_eq!(row.source, a.source);
    assert_eq!(row.reasons, a.reasons);
    assert_eq!(row.rewritten_by.as_deref(), Some("redactor"));
    assert_eq!(row.arguments_sha256, a.arguments_sha256);
    assert_eq!(row.state, "pending");
    assert_eq!(row.resolution, None);
    assert_eq!(row.decided_at, None);
    assert!((row.expires_at - a.expires_at).num_milliseconds().abs() < 5);
    assert!(ar::get(&pool, Uuid::new_v4()).await.unwrap().is_none());
    // O3: an absent record stays NULL; a recorded list round-trips in order.
    assert_eq!(row.required_resources, None);
    let mut b = new_approval(u, "mail__send");
    b.required_resources = Some(vec!["tool:mail__send".into(), "credential:smtp".into(), "volume:scratch".into()]);
    ar::insert(&pool, &b).await.unwrap();
    let row = ar::get(&pool, b.id).await.unwrap().unwrap();
    assert_eq!(row.required_resources, b.required_resources);
}

#[tokio::test]
async fn resolve_with_audit_writes_both_in_one_transaction() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let u = user(&pool, "alice").await;
    let a = new_approval(u, "mail__send");
    ar::insert(&pool, &a).await.unwrap();
    let audit = ApprovalAudit {
        principal: u,
        qualified_tool: "mail__send",
        reason: "approved",
        turn_id: "turn-1",
        via: "channel:chan-1",
        rationale: None,
        agent_run: None,
    };
    assert!(ar::resolve_with_audit(&pool, a.id, "approved", "channel", &audit).await.unwrap());
    let row = ar::get(&pool, a.id).await.unwrap().unwrap();
    assert_eq!(row.state, "approved");
    assert_eq!(row.resolution.as_deref(), Some("channel"));
    assert!(row.decided_at.is_some());
    let audits: Vec<(String, String, String, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT resource, verdict, reason, turn_id, via FROM authz_audit WHERE principal = $1",
    )
    .bind(u)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        audits,
        vec![(
            "approval:mail__send".to_string(),
            "allow".to_string(),
            "approved".to_string(),
            Some("turn-1".to_string()),
            Some("channel:chan-1".to_string()),
        )]
    );
}

#[tokio::test]
async fn resolve_with_audit_on_a_resolved_row_returns_false_and_writes_no_audit() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let u = user(&pool, "alice").await;
    let a = new_approval(u, "mail__send");
    ar::insert(&pool, &a).await.unwrap();
    assert!(ar::resolve_row(&pool, a.id, "expired", "timeout").await.unwrap());
    let audit = ApprovalAudit {
        principal: u,
        qualified_tool: "mail__send",
        reason: "approved",
        turn_id: "turn-1",
        via: "api",
        rationale: None,
        agent_run: None,
    };
    assert!(!ar::resolve_with_audit(&pool, a.id, "approved", "api", &audit).await.unwrap());
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE principal = $1")
        .bind(u)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n, 0, "the losing resolution must leave no audit row");
    let row = ar::get(&pool, a.id).await.unwrap().unwrap();
    assert_eq!((row.state.as_str(), row.resolution.as_deref()), ("expired", Some("timeout")));
}

#[tokio::test]
async fn resolve_row_is_conditional() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let u = user(&pool, "alice").await;
    let a = new_approval(u, "mail__send");
    ar::insert(&pool, &a).await.unwrap();
    assert!(ar::resolve_row(&pool, a.id, "denied", "admin").await.unwrap());
    assert!(!ar::resolve_row(&pool, a.id, "approved", "api").await.unwrap());
    assert!(!ar::resolve_row(&pool, Uuid::new_v4(), "approved", "api").await.unwrap());
    let row = ar::get(&pool, a.id).await.unwrap().unwrap();
    assert_eq!((row.state.as_str(), row.resolution.as_deref()), ("denied", Some("admin")));
}

#[tokio::test]
async fn list_page_filters_by_principal_and_state_and_pages_by_keyset() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    let base = Utc::now() - Duration::hours(1);
    // Five alice rows, the middle two sharing a created_at so the id tiebreak is exercised; one bob row.
    let mut alice_rows = Vec::new();
    for (i, offset) in [0i64, 10, 20, 20, 30].into_iter().enumerate() {
        let a = new_approval(alice, &format!("t{i}"));
        ar::insert(&pool, &a).await.unwrap();
        backdate(&pool, a.id, base + Duration::seconds(offset), None).await;
        alice_rows.push(a.id);
    }
    let b = new_approval(bob, "bob_tool");
    ar::insert(&pool, &b).await.unwrap();
    assert!(ar::resolve_row(&pool, alice_rows[0], "denied", "channel").await.unwrap());

    let all = ar::list_page(&pool, None, None, None, 100, true).await.unwrap();
    assert_eq!(all.len(), 6);
    assert_eq!(all[0].id, b.id, "newest first");

    let mine = ar::list_page(&pool, Some(alice), None, None, 100, true).await.unwrap();
    assert_eq!(mine.len(), 5);
    assert!(mine.iter().all(|r| r.principal == alice && r.username.as_deref() == Some("alice")));
    let keys: Vec<_> = mine.iter().map(|r| (r.created_at, r.id)).collect();
    assert!(keys.windows(2).all(|w| w[0] > w[1]), "strictly descending by (created_at, id)");

    let pending = ar::list_page(&pool, Some(alice), Some("pending"), None, 100, true).await.unwrap();
    assert_eq!(pending.len(), 4);
    let denied = ar::list_page(&pool, Some(alice), Some("denied"), None, 100, true).await.unwrap();
    assert_eq!(denied.iter().map(|r| r.id).collect::<Vec<_>>(), vec![alice_rows[0]]);

    // Keyset: pages of 2 walk every row once, strictly older than the previous page's last row.
    let mut seen = Vec::new();
    let mut after = None;
    loop {
        let page = ar::list_page(&pool, Some(alice), None, after, 2, true).await.unwrap();
        if page.is_empty() {
            break;
        }
        after = page.last().map(|r| (r.created_at, r.id));
        seen.extend(page.iter().map(|r| r.id));
    }
    assert_eq!(seen, mine.iter().map(|r| r.id).collect::<Vec<_>>());
}

#[tokio::test]
async fn cancel_pending_for_dead_owners_cancels_only_stale_pending_rows_when_no_owner_is_dead() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let u = user(&pool, "alice").await;
    let pending = new_approval(u, "a");
    let stale = new_approval(u, "b");
    let done = new_approval(u, "c");
    for a in [&pending, &stale, &done] {
        ar::insert(&pool, a).await.unwrap();
    }
    assert!(ar::resolve_row(&pool, done.id, "approved", "channel").await.unwrap());
    sqlx::query("UPDATE approval_request SET expires_at = now() - interval '31 seconds' WHERE id = $1")
        .bind(stale.id)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(ar::cancel_pending_for_dead_owners(&pool, &[], ar::STALE_PENDING_AFTER).await.unwrap(), 1);
    let p = ar::get(&pool, pending.id).await.unwrap().unwrap();
    assert_eq!(p.state, "pending", "an unexpired row of no known owner is left alone");
    let s = ar::get(&pool, stale.id).await.unwrap().unwrap();
    assert_eq!((s.state.as_str(), s.resolution.as_deref()), ("cancelled", Some("coordinator_restart")));
    assert!(s.decided_at.is_some());
    let d = ar::get(&pool, done.id).await.unwrap().unwrap();
    assert_eq!((d.state.as_str(), d.resolution.as_deref()), ("approved", Some("channel")));
    assert_eq!(ar::cancel_pending_for_dead_owners(&pool, &[], ar::STALE_PENDING_AFTER).await.unwrap(), 0);
}

#[tokio::test]
async fn prune_deletes_only_old_resolved_rows() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let u = user(&pool, "alice").await;
    let old = Utc::now() - Duration::days(40);
    let recent = Utc::now() - Duration::days(1);
    let mut ids = Vec::new();
    for tool in ["old_resolved", "recent_resolved", "old_pending"] {
        let a = new_approval(u, tool);
        ar::insert(&pool, &a).await.unwrap();
        ids.push(a.id);
    }
    assert!(ar::resolve_row(&pool, ids[0], "denied", "channel").await.unwrap());
    assert!(ar::resolve_row(&pool, ids[1], "denied", "channel").await.unwrap());
    backdate(&pool, ids[0], old, Some(old)).await;
    backdate(&pool, ids[1], recent, Some(recent)).await;
    backdate(&pool, ids[2], old, None).await;

    let removed = ar::prune_resolved_older_than(&pool, std::time::Duration::from_secs(30 * 86_400))
        .await
        .unwrap();
    assert_eq!(removed, 1);
    assert!(ar::get(&pool, ids[0]).await.unwrap().is_none());
    assert!(ar::get(&pool, ids[1]).await.unwrap().is_some());
    assert!(ar::get(&pool, ids[2]).await.unwrap().is_some(), "a pending row survives however old");
}

#[tokio::test]
async fn resolve_stale_only_closes_old_pending_rows() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let u = user(&pool, "alice").await;
    let age = std::time::Duration::from_secs(30);
    let recent = new_approval(u, "mail__send");
    ar::insert(&pool, &recent).await.unwrap();
    sqlx::query("UPDATE approval_request SET expires_at = now() - interval '10 seconds' WHERE id = $1")
        .bind(recent.id)
        .execute(&pool)
        .await
        .unwrap();
    assert!(!ar::resolve_stale(&pool, recent.id, age).await.unwrap(), "a recently expired row is left alone");
    assert_eq!(ar::get(&pool, recent.id).await.unwrap().unwrap().state, "pending");

    let old = new_approval(u, "mail__send");
    ar::insert(&pool, &old).await.unwrap();
    sqlx::query("UPDATE approval_request SET expires_at = now() - interval '60 seconds' WHERE id = $1")
        .bind(old.id)
        .execute(&pool)
        .await
        .unwrap();
    assert!(ar::resolve_stale(&pool, old.id, age).await.unwrap());
    let row = ar::get(&pool, old.id).await.unwrap().unwrap();
    assert_eq!((row.state.as_str(), row.resolution.as_deref()), ("cancelled", Some("record_failed")));
    assert!(row.decided_at.is_some());
    assert!(!ar::resolve_stale(&pool, old.id, age).await.unwrap(), "already resolved");
}

/// Every path out of `pending` clears the channel code hash (a stale code finds nothing) and the anonymous owner's channel-native
/// subject (a phone number is not kept on a closed row).
#[tokio::test]
async fn every_path_out_of_pending_clears_the_code_hash_and_the_owner_subject() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let u = user(&pool, "alice").await;
    let mut ids = Vec::new();
    for turn in ["t-stale", "t-dead", "t-turn", "t-resolved"] {
        let mut a = new_approval(u, "mail__send");
        a.turn_id = turn.into();
        a.channel_code_hash = Some(format!("hash-{turn}"));
        a.owner_subject = Some(format!("+4915-{turn}"));
        ar::insert(&pool, &a).await.unwrap();
        ids.push(a.id);
    }
    let left = |id: Uuid| {
        let pool = pool.clone();
        async move {
            sqlx::query_as::<_, (String, Option<String>, Option<String>)>("SELECT state, channel_code_hash, owner_subject FROM approval_request WHERE id = $1")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    assert_eq!(left(ids[0]).await.1.as_deref(), Some("hash-t-stale"), "the hash is stored while pending");

    sqlx::query("UPDATE approval_request SET expires_at = now() - interval '60 seconds' WHERE id = $1").bind(ids[0]).execute(&pool).await.unwrap();
    assert!(ar::resolve_stale(&pool, ids[0], std::time::Duration::from_secs(30)).await.unwrap());
    assert_eq!(left(ids[0]).await, ("cancelled".to_string(), None, None), "resolve_stale");

    sqlx::query("UPDATE approval_request SET expires_at = now() - interval '60 seconds' WHERE id = $1").bind(ids[1]).execute(&pool).await.unwrap();
    assert_eq!(ar::cancel_pending_for_dead_owners(&pool, &[], ar::STALE_PENDING_AFTER).await.unwrap(), 1);
    assert_eq!(left(ids[1]).await, ("cancelled".to_string(), None, None), "cancel_pending_for_dead_owners");

    assert_eq!(ar::cancel_pending_for_turn(&pool, "t-turn").await.unwrap(), 1);
    assert_eq!(left(ids[2]).await, ("cancelled".to_string(), None, None), "cancel_pending_for_turn");

    assert!(ar::resolve_row(&pool, ids[3], "approved", "channel").await.unwrap());
    assert_eq!(left(ids[3]).await, ("approved".to_string(), None, None), "resolve_row");
}

/// Migration 0071: the rationale is stored on the row, read back by `get` and `list_page`, and written to the decision
/// audit row in the resolution transaction; absent stays NULL.
#[tokio::test]
async fn the_rationale_is_stored_read_back_and_audited() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let u = user(&pool, "alice").await;
    let mut a = new_approval(u, "mail__send");
    a.rationale = Some("the invoice needs sending".into());
    ar::insert(&pool, &a).await.unwrap();
    let plain = new_approval(u, "mail__send");
    ar::insert(&pool, &plain).await.unwrap();
    assert_eq!(
        ar::get(&pool, a.id).await.unwrap().unwrap().rationale.as_deref(),
        Some("the invoice needs sending")
    );
    assert_eq!(ar::get(&pool, plain.id).await.unwrap().unwrap().rationale, None);
    let listed = ar::list_page(&pool, Some(u), None, None, 10, true).await.unwrap();
    assert_eq!(listed.iter().filter(|r| r.rationale.is_some()).count(), 1);
    let audit = ApprovalAudit {
        principal: u,
        qualified_tool: "mail__send",
        reason: "approved",
        turn_id: "turn-1",
        via: "api",
        rationale: a.rationale.as_deref(),
        agent_run: None,
    };
    assert!(ar::resolve_with_audit(&pool, a.id, "approved", "api", &audit).await.unwrap());
    let got: Option<String> =
        sqlx::query_scalar("SELECT rationale FROM authz_audit WHERE principal = $1 AND resource = 'approval:mail__send'")
            .bind(u)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(got.as_deref(), Some("the invoice needs sending"));
}

#[tokio::test]
async fn list_page_for_takes_a_set_of_principals() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (alice, bob, carol) = (user(&pool, "alice").await, user(&pool, "bob").await, user(&pool, "carol").await);
    let mut ids = Vec::new();
    for (i, p) in [alice, bob, carol, alice].into_iter().enumerate() {
        let a = new_approval(p, &format!("t{i}"));
        ar::insert(&pool, &a).await.unwrap();
        ids.push((p, a.id));
    }
    assert!(ar::resolve_row(&pool, ids[1].1, "denied", "channel").await.unwrap());
    let both = ar::list_page_for(&pool, &[alice, bob], None, None, 100, true).await.unwrap();
    assert_eq!(both.len(), 3);
    assert!(both.iter().all(|r| r.principal != carol));
    let keys: Vec<_> = both.iter().map(|r| (r.created_at, r.id)).collect();
    assert!(keys.windows(2).all(|w| w[0] > w[1]), "newest first");
    let denied = ar::list_page_for(&pool, &[alice, bob], Some("denied"), None, 100, true).await.unwrap();
    assert_eq!(denied.iter().map(|r| r.id).collect::<Vec<_>>(), vec![ids[1].1]);
    let page = ar::list_page_for(&pool, &[alice, bob], None, Some(keys[0]), 100, true).await.unwrap();
    assert_eq!(page.len(), 2, "strictly older than the cursor");
    assert!(ar::list_page_for(&pool, &[], None, None, 100, true).await.unwrap().is_empty());
    assert!(ar::list_parked_pending_for(&pool, &[alice, bob]).await.unwrap().is_empty(), "no parked rows here");
}
