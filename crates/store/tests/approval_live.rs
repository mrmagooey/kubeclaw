//! `approval_request::decide_live` and its readers (HA R8 task 2): the row-based decision, the live code lookup, the listing and the
//! owner lookup.

use chrono::{DateTime, Duration as Dur, Utc};
use kubeclaw_store::access_grant::{self, CreateOutcome, NewGrant, Scope};
use kubeclaw_store::agent_run::{self, NewRun, RunStatus, StartedBy};
use kubeclaw_store::approval_request::{
    self as ar, ApprovalRow, Check, Decider, LiveDecision, LiveOutcome, NewApproval, ParkedDecision,
};
use kubeclaw_store::ANONYMOUS_PRINCIPAL;
use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

const DIGEST: &str = "abababababababababababababababababababababababababababababababab";
const OTHER_DIGEST: &str = "cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd";

struct World {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    alice: Uuid,
    bob: Uuid,
    op: Uuid,
}

async fn world() -> World {
    let (pool, g) = kubeclaw_test_support::fresh_db_with(
        sqlx::postgres::PgPoolOptions::new().max_connections(6),
    )
    .await;
    insert_channel(&pool, "c1", "none").await;
    let alice = insert_user(&pool, "alice", None, "active").await;
    let bob = insert_user(&pool, "bob", None, "active").await;
    let op = insert_user(&pool, "op", None, "active").await;
    World {
        pool,
        _g: g,
        alice,
        bob,
        op,
    }
}

fn req(principal: Uuid) -> NewApproval {
    NewApproval {
        id: Uuid::new_v4(),
        principal,
        turn_id: "turn-1".into(),
        channel_instance: "c1".into(),
        conversation_ref: "room".into(),
        tool: "mail__send".into(),
        source: json!({"kind": "capability", "capability": "mail"}),
        reasons: json!([]),
        rewritten_by: None,
        arguments_sha256: DIGEST.into(),
        rationale: Some("to tell bob".into()),
        expires_at: Utc::now() + Dur::minutes(5),
        required_resources: None,
        channel_code_hash: None,
        owner_subject: None,
    }
}

async fn insert(w: &World, a: &NewApproval) {
    ar::insert(&w.pool, a).await.unwrap();
}

fn decision<'a>(
    id: Uuid,
    d: ParkedDecision,
    decider: Decider,
    check: Check<'a>,
    digest: Option<&'a str>,
) -> LiveDecision<'a> {
    let (resolution, via) = match decider {
        Decider::Owner(_) => ("api", "api".to_string()),
        Decider::Operator => ("admin", "admin".to_string()),
        Decider::Delegate { delegate, .. } => ("delegate", format!("delegate:{delegate}")),
    };
    let channel = matches!(check, Check::Channel { .. } | Check::Code { .. });
    LiveDecision {
        id,
        decision: d,
        decider,
        check,
        digest,
        resolution: if channel { "channel" } else { resolution },
        via: if channel { "channel:c1".into() } else { via }.leak(),
        audit_reason: if d == ParkedDecision::Approve {
            "approved"
        } else {
            "denied"
        },
    }
}

async fn by_owner(w: &World, id: Uuid, d: ParkedDecision, digest: &str) -> LiveOutcome {
    let dec = decision(
        id,
        d,
        Decider::Owner(w.alice),
        Check::Api { principal: w.alice },
        Some(digest),
    );
    ar::decide_live(&w.pool, &dec).await.unwrap()
}

async fn audits(w: &World) -> Vec<(String, String, Option<String>, Option<String>)> {
    sqlx::query_as(
        "SELECT verdict, reason, via, rationale FROM authz_audit WHERE resource = 'approval:mail__send' ORDER BY id",
    )
    .fetch_all(&w.pool)
    .await
    .unwrap()
}

async fn events(w: &World, id: Uuid, kind: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM approval_event WHERE approval_id = $1 AND kind = $2")
        .bind(id)
        .bind(kind)
        .fetch_one(&w.pool)
        .await
        .unwrap()
}

fn decided(o: LiveOutcome) -> ApprovalRow {
    match o {
        LiveOutcome::Decided(r) => *r,
        other => panic!("expected Decided, got {other:?}"),
    }
}

#[tokio::test]
async fn an_owner_decision_moves_the_row_writes_one_audit_and_clears_the_code_hash() {
    let w = world().await;
    let mut a = req(w.alice);
    a.channel_code_hash = Some("h1".into());
    insert(&w, &a).await;
    let row = decided(by_owner(&w, a.id, ParkedDecision::Approve, DIGEST).await);
    assert_eq!(row.state, "approved");
    assert_eq!(row.resolution.as_deref(), Some("api"));
    assert!(row.decided_at.is_some());
    let hash: Option<String> =
        sqlx::query_scalar("SELECT channel_code_hash FROM approval_request WHERE id = $1")
            .bind(a.id)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(hash, None);
    assert_eq!(
        audits(&w).await,
        vec![(
            "allow".into(),
            "approved".into(),
            Some("api".into()),
            Some("to tell bob".into())
        )]
    );
    assert_eq!(events(&w, a.id, "resolved").await, 1);
    match by_owner(&w, a.id, ParkedDecision::Deny, DIGEST).await {
        LiveOutcome::NotPending { state } => assert_eq!(state, "approved"),
        other => panic!("{other:?}"),
    }
    assert_eq!(
        audits(&w).await.len(),
        1,
        "the refused decision wrote no audit row"
    );
}

async fn grant(w: &World, scopes: &[Scope]) -> Uuid {
    let new = NewGrant {
        delegate_id: w.bob,
        target_id: w.alice,
        scopes: scopes.to_vec(),
        granted_by: w.op,
        reason: "team lead".into(),
        expires_at: Some(Utc::now() + Dur::hours(1)),
    };
    match access_grant::create(&w.pool, &new).await.unwrap() {
        CreateOutcome::Created(g) => g.id,
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn an_operator_may_only_deny_and_a_delegate_needs_a_live_grant_inside_the_statement() {
    let w = world().await;
    // Operator: approve matches nothing, deny decides with resolution admin.
    let a = req(w.alice);
    insert(&w, &a).await;
    let approve = decision(
        a.id,
        ParkedDecision::Approve,
        Decider::Operator,
        Check::Admin,
        Some(DIGEST),
    );
    assert!(matches!(
        ar::decide_live(&w.pool, &approve).await.unwrap(),
        LiveOutcome::NotFound
    ));
    assert!(audits(&w).await.is_empty());
    let deny = decision(
        a.id,
        ParkedDecision::Deny,
        Decider::Operator,
        Check::Admin,
        Some(DIGEST),
    );
    let row = decided(ar::decide_live(&w.pool, &deny).await.unwrap());
    assert_eq!(
        (row.state.as_str(), row.resolution.as_deref()),
        ("denied", Some("admin"))
    );
    // A read-only grant cannot decide; an approvals_decide grant can, and the row names the delegate and the grant.
    let b = req(w.alice);
    insert(&w, &b).await;
    let read_only = grant(&w, &[Scope::ApprovalsRead]).await;
    let by = Decider::Delegate {
        delegate: w.bob,
        grant_id: read_only,
    };
    let d = decision(
        b.id,
        ParkedDecision::Approve,
        by,
        Check::Api { principal: w.alice },
        Some(DIGEST),
    );
    assert!(matches!(
        ar::decide_live(&w.pool, &d).await.unwrap(),
        LiveOutcome::NotFound
    ));
    sqlx::query("UPDATE access_grant SET revoked_at = now(), revoked_by = $2 WHERE id = $1")
        .bind(read_only)
        .bind(w.op)
        .execute(&w.pool)
        .await
        .unwrap();
    let g = grant(&w, &[Scope::ApprovalsDecide]).await;
    let by = Decider::Delegate {
        delegate: w.bob,
        grant_id: g,
    };
    let d = decision(
        b.id,
        ParkedDecision::Approve,
        by,
        Check::Api { principal: w.alice },
        Some(DIGEST),
    );
    let row = decided(ar::decide_live(&w.pool, &d).await.unwrap());
    assert_eq!(row.decided_by_delegate, Some(w.bob));
    let stored: Option<Uuid> =
        sqlx::query_scalar("SELECT decided_grant_id FROM approval_request WHERE id = $1")
            .bind(b.id)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(stored, Some(g));
    // The grant is revoked AFTER the head was read and the audit row was about to be written: an open transaction holds the audit
    // table, the revoke commits, the table is released, and the statement (which starts after the revoke) must refuse.
    let c = req(w.alice);
    insert(&w, &c).await;
    let g2 = g;
    let by = Decider::Delegate {
        delegate: w.bob,
        grant_id: g2,
    };
    let mut hold = w.pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE authz_audit IN SHARE ROW EXCLUSIVE MODE")
        .execute(&mut *hold)
        .await
        .unwrap();
    let pool = w.pool.clone();
    let id = c.id;
    let alice = w.alice;
    let task = tokio::spawn(async move {
        let d = decision(
            id,
            ParkedDecision::Approve,
            by,
            Check::Api { principal: alice },
            Some(DIGEST),
        );
        ar::decide_live(&pool, &d).await.unwrap()
    });
    wait_for_blocked(&w.pool, 1).await;
    sqlx::query("UPDATE access_grant SET revoked_at = now(), revoked_by = $2 WHERE id = $1")
        .bind(g2)
        .bind(w.op)
        .execute(&w.pool)
        .await
        .unwrap();
    hold.rollback().await.unwrap();
    assert!(matches!(task.await.unwrap(), LiveOutcome::NotFound));
    let state: String = sqlx::query_scalar("SELECT state FROM approval_request WHERE id = $1")
        .bind(c.id)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(state, "pending");
    assert_eq!(
        audits(&w).await.len(),
        2,
        "only the two committed decisions left audit rows"
    );
}

/// Waits (deadline 10 s) until `n` lock requests of this database are not granted.
async fn wait_for_blocked(pool: &PgPool, n: i64) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let blocked: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_locks l JOIN pg_stat_activity s ON s.pid = l.pid \
             WHERE NOT l.granted AND s.datname = current_database()",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        if blocked >= n {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "no {n} blocked lock requests"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn the_digest_binds_and_a_mismatch_is_reported_only_to_a_caller_who_could_decide() {
    let w = world().await;
    let mut a = req(w.alice);
    a.channel_code_hash = Some("h1".into());
    insert(&w, &a).await;
    assert!(matches!(
        by_owner(&w, a.id, ParkedDecision::Approve, OTHER_DIGEST).await,
        LiveOutcome::Mismatch
    ));
    // Bob is not the owner: no oracle.
    let d = decision(
        a.id,
        ParkedDecision::Approve,
        Decider::Owner(w.bob),
        Check::Api { principal: w.bob },
        Some(OTHER_DIGEST),
    );
    assert!(matches!(
        ar::decide_live(&w.pool, &d).await.unwrap(),
        LiveOutcome::NotFound
    ));
    // An operator may learn of a mismatch on a deny, not on an approve.
    let d = decision(
        a.id,
        ParkedDecision::Deny,
        Decider::Operator,
        Check::Admin,
        Some(OTHER_DIGEST),
    );
    assert!(matches!(
        ar::decide_live(&w.pool, &d).await.unwrap(),
        LiveOutcome::Mismatch
    ));
    let d = decision(
        a.id,
        ParkedDecision::Approve,
        Decider::Operator,
        Check::Admin,
        Some(OTHER_DIGEST),
    );
    assert!(matches!(
        ar::decide_live(&w.pool, &d).await.unwrap(),
        LiveOutcome::NotFound
    ));
    // A channel decider of another conversation learns nothing.
    let other = Check::Channel {
        instance: "c1",
        conversation_ref: "elsewhere",
        subject: None,
    };
    let d = decision(
        a.id,
        ParkedDecision::Approve,
        Decider::Owner(w.alice),
        other,
        Some(OTHER_DIGEST),
    );
    assert!(matches!(
        ar::decide_live(&w.pool, &d).await.unwrap(),
        LiveOutcome::NotFound
    ));
    assert!(audits(&w).await.is_empty());
    // A code names the request: the stored digest binds, no digest is passed.
    let code = Check::Code {
        instance: "c1",
        conversation_ref: "room",
        principal: w.alice,
        subject: None,
        code_hash: "h1",
    };
    let d = decision(
        a.id,
        ParkedDecision::Approve,
        Decider::Owner(w.alice),
        code,
        None,
    );
    assert_eq!(
        decided(ar::decide_live(&w.pool, &d).await.unwrap()).state,
        "approved"
    );
}

#[tokio::test]
async fn an_expired_row_is_not_pending_for_api_and_admin_but_not_found_for_channel_and_code() {
    let w = world().await;
    let mut a = req(w.alice);
    a.channel_code_hash = Some("h1".into());
    a.expires_at = Utc::now() + Dur::seconds(30);
    insert(&w, &a).await;
    // Still ahead of the database clock: a channel decision wins on a sibling row.
    let live = req(w.alice);
    insert(&w, &live).await;
    let chan = Check::Channel {
        instance: "c1",
        conversation_ref: "room",
        subject: None,
    };
    let d = decision(
        live.id,
        ParkedDecision::Approve,
        Decider::Owner(w.alice),
        chan,
        Some(DIGEST),
    );
    assert_eq!(
        decided(ar::decide_live(&w.pool, &d).await.unwrap()).state,
        "approved"
    );
    // Now past the deadline (the row is still `pending`: the owner's expiry has not run).
    sqlx::query(
        "UPDATE approval_request SET expires_at = now() - interval '1 second' WHERE id = $1",
    )
    .bind(a.id)
    .execute(&w.pool)
    .await
    .unwrap();
    match by_owner(&w, a.id, ParkedDecision::Approve, DIGEST).await {
        LiveOutcome::NotPending { state } => assert_eq!(state, "expired"),
        other => panic!("{other:?}"),
    }
    let d = decision(
        a.id,
        ParkedDecision::Deny,
        Decider::Operator,
        Check::Admin,
        Some(DIGEST),
    );
    match ar::decide_live(&w.pool, &d).await.unwrap() {
        LiveOutcome::NotPending { state } => assert_eq!(state, "expired"),
        other => panic!("{other:?}"),
    }
    let d = decision(
        a.id,
        ParkedDecision::Approve,
        Decider::Owner(w.alice),
        chan,
        Some(DIGEST),
    );
    assert!(matches!(
        ar::decide_live(&w.pool, &d).await.unwrap(),
        LiveOutcome::NotFound
    ));
    let code = Check::Code {
        instance: "c1",
        conversation_ref: "room",
        principal: w.alice,
        subject: None,
        code_hash: "h1",
    };
    let d = decision(
        a.id,
        ParkedDecision::Approve,
        Decider::Owner(w.alice),
        code,
        None,
    );
    assert!(matches!(
        ar::decide_live(&w.pool, &d).await.unwrap(),
        LiveOutcome::NotFound
    ));
    assert_eq!(
        audits(&w).await.len(),
        1,
        "only the decision made before the deadline"
    );
    // The owner's expiry has no time predicate and still resolves it.
    assert!(ar::resolve_row(&w.pool, a.id, "expired", "timeout")
        .await
        .unwrap());
}

async fn try_it(pool: &PgPool, id: Uuid, who: Uuid, check: Check<'_>) -> LiveOutcome {
    let d = decision(
        id,
        ParkedDecision::Approve,
        Decider::Owner(who),
        check,
        Some(DIGEST),
    );
    ar::decide_live(pool, &d).await.unwrap()
}

#[tokio::test]
async fn a_channel_check_needs_instance_conversation_principal_and_subject() {
    let w = world().await;
    let anon = |subject: Option<&str>| {
        let mut a = req(ANONYMOUS_PRINCIPAL);
        a.owner_subject = subject.map(str::to_string);
        a
    };
    let chan = |instance, conversation_ref, subject| Check::Channel {
        instance,
        conversation_ref,
        subject,
    };
    let alice_row = anon(Some("alice"));
    insert(&w, &alice_row).await;
    for (who, check) in [
        (ANONYMOUS_PRINCIPAL, chan("c1", "room", Some("bob"))),
        (ANONYMOUS_PRINCIPAL, chan("c1", "room", None)),
        (ANONYMOUS_PRINCIPAL, chan("c1", "other", Some("alice"))),
        (ANONYMOUS_PRINCIPAL, chan("c2", "room", Some("alice"))),
        (w.bob, chan("c1", "room", Some("alice"))),
    ] {
        assert!(matches!(
            try_it(&w.pool, alice_row.id, who, check).await,
            LiveOutcome::NotFound
        ));
    }
    assert!(matches!(
        try_it(
            &w.pool,
            alice_row.id,
            ANONYMOUS_PRINCIPAL,
            chan("c1", "room", Some("alice"))
        )
        .await,
        LiveOutcome::Decided(_)
    ));
    // A NULL stored subject matches no anonymous decider.
    let null_row = anon(None);
    insert(&w, &null_row).await;
    for subject in [None, Some("alice")] {
        assert!(matches!(
            try_it(
                &w.pool,
                null_row.id,
                ANONYMOUS_PRINCIPAL,
                chan("c1", "room", subject)
            )
            .await,
            LiveOutcome::NotFound
        ));
    }
    // A linked principal ignores the subject but not the conversation.
    let linked = req(w.alice);
    insert(&w, &linked).await;
    assert!(matches!(
        try_it(&w.pool, linked.id, w.alice, chan("c1", "other", Some("x"))).await,
        LiveOutcome::NotFound
    ));
    assert!(matches!(
        try_it(
            &w.pool,
            linked.id,
            w.alice,
            chan("c1", "room", Some("whoever"))
        )
        .await,
        LiveOutcome::Decided(_)
    ));
}

#[tokio::test]
async fn a_parked_row_is_never_decided_by_decide_live() {
    let w = world().await;
    let a = req(w.alice);
    let mut conn = w.pool.acquire().await.unwrap();
    ar::insert_in(&mut conn, &a, None, true, None)
        .await
        .unwrap();
    drop(conn);
    assert!(matches!(
        by_owner(&w, a.id, ParkedDecision::Approve, DIGEST).await,
        LiveOutcome::NotFound
    ));
    let d = decision(
        a.id,
        ParkedDecision::Deny,
        Decider::Operator,
        Check::Admin,
        Some(DIGEST),
    );
    assert!(matches!(
        ar::decide_live(&w.pool, &d).await.unwrap(),
        LiveOutcome::NotFound
    ));
    assert!(audits(&w).await.is_empty());
}

async fn backdate(w: &World, id: Uuid, created: DateTime<Utc>) {
    sqlx::query("UPDATE approval_request SET created_at = $2 WHERE id = $1")
        .bind(id)
        .bind(created)
        .execute(&w.pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn find_pending_by_code_matches_live_and_parked_rows_by_owner_and_subject_and_takes_the_oldest(
) {
    let w = world().await;
    let find = |hash: &'static str, who: Uuid, subject: Option<&'static str>| {
        let pool = w.pool.clone();
        async move {
            ar::find_pending_by_code(&pool, hash, "c1", "room", who, subject)
                .await
                .unwrap()
        }
    };
    let mut live = req(w.alice);
    live.channel_code_hash = Some("h".into());
    insert(&w, &live).await;
    let mut parked = req(w.alice);
    parked.channel_code_hash = Some("h".into());
    let mut conn = w.pool.acquire().await.unwrap();
    ar::insert_in(&mut conn, &parked, None, true, None)
        .await
        .unwrap();
    drop(conn);
    backdate(&w, live.id, Utc::now() - Dur::minutes(2)).await;
    let m = find("h", w.alice, None).await.unwrap();
    assert_eq!((m.id, m.parked), (live.id, false));
    assert_eq!(m.arguments_sha256, DIGEST);
    assert!(ar::resolve_row(&w.pool, live.id, "approved", "api")
        .await
        .unwrap());
    let m = find("h", w.alice, None).await.unwrap();
    assert_eq!((m.id, m.parked), (parked.id, true));
    // Another owner, another hash: nothing. A linked owner ignores the subject.
    assert!(find("h", w.bob, None).await.is_none());
    assert!(find("other", w.alice, None).await.is_none());
    assert!(find("h", w.alice, Some("anything")).await.is_some());
    // Anonymous owners: the subject must equal the stored one; NULL on either side matches nothing.
    let mut a = req(ANONYMOUS_PRINCIPAL);
    a.channel_code_hash = Some("anon".into());
    a.owner_subject = Some("alice".into());
    insert(&w, &a).await;
    let mut n = req(ANONYMOUS_PRINCIPAL);
    n.channel_code_hash = Some("null".into());
    insert(&w, &n).await;
    assert_eq!(
        find("anon", ANONYMOUS_PRINCIPAL, Some("alice"))
            .await
            .unwrap()
            .id,
        a.id
    );
    assert!(find("anon", ANONYMOUS_PRINCIPAL, Some("bob"))
        .await
        .is_none());
    assert!(find("anon", ANONYMOUS_PRINCIPAL, None).await.is_none());
    assert!(find("null", ANONYMOUS_PRINCIPAL, None).await.is_none());
    assert!(find("null", ANONYMOUS_PRINCIPAL, Some("alice"))
        .await
        .is_none());
}

#[tokio::test]
async fn find_pending_by_code_ignores_resolved_expired_and_foreign_rows() {
    let w = world().await;
    let mut resolved = req(w.alice);
    resolved.channel_code_hash = Some("r".into());
    insert(&w, &resolved).await;
    // A resolver clears the hash, so a leftover hash on a decided row is forced here to prove the state predicate itself.
    sqlx::query("UPDATE approval_request SET state = 'approved', resolution = 'api', decided_at = now() WHERE id = $1")
        .bind(resolved.id)
        .execute(&w.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE approval_request SET channel_code_hash = 'r' WHERE id = $1")
        .bind(resolved.id)
        .execute(&w.pool)
        .await
        .unwrap();
    let mut expired = req(w.alice);
    expired.channel_code_hash = Some("e".into());
    insert(&w, &expired).await;
    sqlx::query(
        "UPDATE approval_request SET expires_at = now() - interval '1 second' WHERE id = $1",
    )
    .bind(expired.id)
    .execute(&w.pool)
    .await
    .unwrap();
    let mut foreign = req(w.alice);
    foreign.channel_code_hash = Some("f".into());
    foreign.conversation_ref = "elsewhere".into();
    insert(&w, &foreign).await;
    for hash in ["r", "e", "f"] {
        assert!(
            ar::find_pending_by_code(&w.pool, hash, "c1", "room", w.alice, None)
                .await
                .unwrap()
                .is_none(),
            "{hash}"
        );
    }
    assert!(
        ar::find_pending_by_code(&w.pool, "f", "c2", "elsewhere", w.alice, None)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        ar::find_pending_by_code(&w.pool, "f", "c1", "elsewhere", w.alice, None)
            .await
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn pending_page_lists_live_and_parked_unexpired_rows_newest_first_and_pages_stably() {
    let w = world().await;
    let base = Utc::now() - Dur::minutes(10);
    let mut ids = vec![];
    for i in 0..5 {
        let a = req(if i == 3 { w.bob } else { w.alice });
        if i == 1 {
            let mut conn = w.pool.acquire().await.unwrap();
            ar::insert_in(&mut conn, &a, None, true, None)
                .await
                .unwrap();
        } else {
            insert(&w, &a).await;
        }
        backdate(&w, a.id, base + Dur::seconds(i)).await;
        ids.push(a.id);
    }
    let gone = req(w.alice);
    insert(&w, &gone).await;
    assert!(ar::resolve_row(&w.pool, gone.id, "denied", "api")
        .await
        .unwrap());
    let late = req(w.alice);
    insert(&w, &late).await;
    sqlx::query(
        "UPDATE approval_request SET expires_at = now() - interval '1 second' WHERE id = $1",
    )
    .bind(late.id)
    .execute(&w.pool)
    .await
    .unwrap();
    let all = ar::pending_page(&w.pool, None, None, 50).await.unwrap();
    let newest_first: Vec<Uuid> = ids.iter().rev().copied().collect();
    assert_eq!(all.iter().map(|r| r.id).collect::<Vec<_>>(), newest_first);
    let mine = ar::pending_page(&w.pool, Some(w.alice), None, 50)
        .await
        .unwrap();
    assert_eq!(mine.len(), 4);
    let mut seen = vec![];
    let mut after = None;
    loop {
        let page = ar::pending_page(&w.pool, None, after, 2).await.unwrap();
        if page.is_empty() {
            break;
        }
        let last = page.last().unwrap();
        after = Some((last.created_at, last.id));
        seen.extend(page.iter().map(|r| r.id));
    }
    assert_eq!(seen, newest_first);
    let many = ar::get_many(&w.pool, &[ids[0], ids[4], Uuid::new_v4(), gone.id])
        .await
        .unwrap();
    assert_eq!(many.len(), 3);
    assert!(ar::get_many(&w.pool, &[]).await.unwrap().is_empty());
}

fn run_of(w: &World) -> NewRun {
    NewRun {
        chain_depth: 0,
        started_by: StartedBy::Model,
        started_via: None,
        approval_reachable: false,
        run_depth: 0,
        parent_run_id: None,
        api_key: None,
        attachments: vec![],
        id: None,
        profile: "general".into(),
        mode: "background".into(),
        principal: w.alice,
        conversation_id: Uuid::nil(),
        channel_instance_id: "c1".into(),
        conversation_ref: "room".into(),
        parent_turn_id: "turn-1".into(),
        parent_tool_use_id: "tu-1".into(),
        task_id: None,
        status: RunStatus::Running,
        profile_snapshot: json!({"name": "general"}),
        effective_tools: json!(["echo"]),
        model: None,
        task_text: "look into it".into(),
    }
}

async fn insert_turn(w: &World, id: Uuid, kind: &str, owner: Uuid, admitted_by: Option<Uuid>) {
    sqlx::query(
        "INSERT INTO turn (id, kind, channel_instance_id, conversation_ref, principal_id, state, owner_instance, lease_until, admitted_by) \
         VALUES ($1, $2, 'c1', 'room', $3, 'running', $4, now() + interval '1 minute', $5)",
    )
    .bind(id)
    .bind(kind)
    .bind(w.alice)
    .bind(owner)
    .bind(admitted_by)
    .execute(&w.pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn owner_of_approval_uses_owner_instance_and_not_admitted_by() {
    let w = world().await;
    let (admitter, claimer) = (Uuid::new_v4(), Uuid::new_v4());
    let turn = Uuid::new_v4();
    insert_turn(&w, turn, "inbound", claimer, Some(admitter)).await;
    let mut a = req(w.alice);
    a.turn_id = turn.to_string();
    insert(&w, &a).await;
    assert_eq!(
        ar::owner_of_approval(&w.pool, a.id).await.unwrap(),
        Some(claimer)
    );
    assert_eq!(
        ar::owner_of_approval(&w.pool, Uuid::new_v4())
            .await
            .unwrap(),
        None
    );
    // A turn id that names no turn (a test id) has no owner.
    let b = req(w.alice);
    insert(&w, &b).await;
    assert_eq!(ar::owner_of_approval(&w.pool, b.id).await.unwrap(), None);
}

#[tokio::test]
async fn owner_of_approval_skips_maintenance_rows_and_follows_an_agent_run() {
    let w = world().await;
    let maint_owner = Uuid::new_v4();
    let maint = Uuid::new_v4();
    insert_turn(&w, maint, "maintenance", maint_owner, None).await;
    let mut a = req(w.alice);
    a.turn_id = maint.to_string();
    insert(&w, &a).await;
    assert_eq!(
        ar::owner_of_approval(&w.pool, a.id).await.unwrap(),
        None,
        "a maintenance row holds a slot and owns no approval"
    );
    let conv: Uuid = sqlx::query_scalar(
        "INSERT INTO conversation (id, channel_instance_id, conversation_ref) VALUES (gen_random_uuid(), 'c1', 'room') RETURNING id",
    )
    .fetch_one(&w.pool)
    .await
    .unwrap();
    let mut run = run_of(&w);
    run.conversation_id = conv;
    let run_owner = Uuid::new_v4();
    let run_id = agent_run::insert(
        &w.pool,
        &run,
        run_owner,
        std::time::Duration::from_secs(60),
        None,
    )
    .await
    .unwrap();
    sqlx::query("UPDATE approval_request SET agent_run_id = $2 WHERE id = $1")
        .bind(a.id)
        .bind(run_id)
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(
        ar::owner_of_approval(&w.pool, a.id).await.unwrap(),
        Some(run_owner)
    );
}

#[tokio::test]
async fn state_of_reports_the_delegate_and_none_for_a_missing_row() {
    let w = world().await;
    let a = req(w.alice);
    insert(&w, &a).await;
    let s = ar::state_of(&w.pool, a.id).await.unwrap().unwrap();
    assert_eq!(
        (s.state.as_str(), s.resolution, s.decided_by_delegate),
        ("pending", None, None)
    );
    assert!(s.decided_at.is_none());
    let g = grant(&w, &[Scope::ApprovalsDecide]).await;
    let by = Decider::Delegate {
        delegate: w.bob,
        grant_id: g,
    };
    let d = decision(
        a.id,
        ParkedDecision::Deny,
        by,
        Check::Api { principal: w.alice },
        Some(DIGEST),
    );
    decided(ar::decide_live(&w.pool, &d).await.unwrap());
    let s = ar::state_of(&w.pool, a.id).await.unwrap().unwrap();
    assert_eq!(s.state, "denied");
    assert_eq!(s.resolution.as_deref(), Some("delegate"));
    assert_eq!(s.decided_by_delegate, Some(w.bob));
    assert!(s.decided_at.is_some());
    assert!(ar::state_of(&w.pool, Uuid::new_v4())
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn a_turn_id_that_is_not_a_uuid_has_no_owner_and_cannot_fail_the_lookup() {
    let w = world().await;
    for odd in [
        "not-a-uuid",
        "",
        "0123456789abcdef0123456789abcdef",
        "{00000000-0000-0000-0000-000000000000}",
        "zzzzzzzz-zzzz-zzzz-zzzz-zzzzzzzzzzzz",
    ] {
        let mut a = req(w.alice);
        a.turn_id = odd.to_string();
        insert(&w, &a).await;
        assert_eq!(
            ar::owner_of_approval(&w.pool, a.id).await.unwrap(),
            None,
            "turn_id {odd:?}"
        );
    }
    // Only the canonical lowercase text names a turn (the form every turn id is stored in).
    let (turn, owner) = (Uuid::new_v4(), Uuid::new_v4());
    insert_turn(&w, turn, "inbound", owner, None).await;
    let mut a = req(w.alice);
    a.turn_id = turn.to_string().to_uppercase();
    insert(&w, &a).await;
    assert_eq!(
        ar::owner_of_approval(&w.pool, a.id).await.unwrap(),
        None,
        "the stored form is the lowercase text of the uuid, as before"
    );
}

#[tokio::test]
async fn an_api_decision_without_a_digest_is_refused_in_every_build() {
    let w = world().await;
    let a = req(w.alice);
    insert(&w, &a).await;
    let dec = decision(
        a.id,
        ParkedDecision::Approve,
        Decider::Owner(w.alice),
        Check::Api { principal: w.alice },
        None,
    );
    let err = ar::decide_live(&w.pool, &dec).await.expect_err("refused");
    assert!(err.to_string().contains("binds to the digest"), "{err}");
    assert_eq!(rows_state(&w, a.id).await, "pending");
}

#[tokio::test]
async fn an_admin_decision_without_a_digest_is_refused_in_every_build() {
    let w = world().await;
    let a = req(w.alice);
    insert(&w, &a).await;
    let dec = decision(
        a.id,
        ParkedDecision::Deny,
        Decider::Operator,
        Check::Admin,
        None,
    );
    let err = ar::decide_live(&w.pool, &dec).await.expect_err("refused");
    assert!(err.to_string().contains("binds to the digest"), "{err}");
    assert_eq!(rows_state(&w, a.id).await, "pending");
}

#[tokio::test]
async fn a_channel_decision_without_a_digest_is_refused_in_every_build() {
    let w = world().await;
    let a = req(w.alice);
    insert(&w, &a).await;
    let check = Check::Channel {
        instance: "c1",
        conversation_ref: "room",
        subject: None,
    };
    let dec = decision(
        a.id,
        ParkedDecision::Approve,
        Decider::Owner(w.alice),
        check,
        None,
    );
    let err = ar::decide_live(&w.pool, &dec).await.expect_err("refused");
    assert!(err.to_string().contains("binds to the digest"), "{err}");
    assert_eq!(rows_state(&w, a.id).await, "pending");
}

async fn rows_state(w: &World, id: Uuid) -> String {
    sqlx::query_scalar("SELECT state FROM approval_request WHERE id = $1")
        .bind(id)
        .fetch_one(&w.pool)
        .await
        .unwrap()
}
