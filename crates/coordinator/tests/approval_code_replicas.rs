//! `/approve CODE` and `/deny CODE` on any replica (docs/specs/2026-12-11-v2-coordinator-ha.md HA-D12, HA-D19; plan R8 task 5). "A" runs
//! the gated turn; "B" and "C" are peers with their own `TurnControl` over the same database, so a code decided there reaches A's gate only
//! through the row.

mod common;

use std::time::Duration;

use common::approvals_world::*;
use common::done;
use kubeclaw_coordinator::channel::approval_cmd::decide_code_result;
use kubeclaw_coordinator::turn::approval::{code_hash, Decision};
use kubeclaw_coordinator::turn::control::Owner;
use kubeclaw_coordinator::TurnDeps;
use kubeclaw_store::approval_request::{self as ar, NewApproval};
use kubeclaw_store::{code_attempt, PrincipalId, ANONYMOUS_PRINCIPAL};
use serde_json::json;
use uuid::Uuid;

const FAIL: &str = "no_pending_approval";
const HOUR: Duration = Duration::from_secs(3600);

async fn wired() -> (W, Peer) {
    let w = world_wired(
        vec![batch("c1"), done()],
        Duration::from_secs(60),
        Wiring {
            poll: Duration::from_millis(500),
            bus: true,
        },
    )
    .await;
    let b = peer(&w).await;
    (w, b)
}

/// The deps of a peer process: A's world with the peer's own `TurnControl`.
fn deps_of(w: &W, p: &Peer) -> TurnDeps {
    let mut d = common::rich_deps(w.pool.clone(), w.llm.clone(), w.cap.clone(), w.sink.clone());
    d.turn_control = p.turns.clone();
    d
}

fn alice(w: &W) -> Owner {
    Owner::new(w.alice, NATIVE)
}

/// The code of the `n`-th (zero based) prompt frame.
fn code_of(w: &W, n: usize) -> String {
    let text = w.sink.requests.lock().unwrap()[n].prompt_text.clone();
    text.split("/approve ")
        .nth(1)
        .expect("a prompt with a code")[..6]
        .to_string()
}

async fn code_cmd(
    d: &TurnDeps,
    conv: &str,
    owner: &Owner,
    code: &str,
    decision: Decision,
) -> Result<&'static str, &'static str> {
    decide_code_result(d, (CHAN, conv), owner, code, decision).await
}

async fn failures(w: &W) -> i64 {
    sqlx::query_scalar("SELECT COALESCE(sum(cardinality(failures)), 0)::bigint FROM code_attempt")
        .fetch_one(&w.pool)
        .await
        .unwrap()
}

async fn count_failures(w: &W, conv: &str, who: Uuid, n: i64) {
    let key = code_attempt::code_key(CHAN, conv, who);
    for _ in 0..n {
        code_attempt::record_failure_at(&w.pool, None, &key)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn approve_code_on_b_decides_a_live_approval_of_a() {
    let (w, b) = wired().await;
    let (r, id, _sha) = start(&w, "c1").await;
    let d = deps_of(&w, &b);
    let code = code_of(&w, 0);
    assert_eq!(
        code_cmd(&d, "c1", &alice(&w), &code, Decision::Approve).await,
        Ok("Approved.")
    );
    tokio::time::timeout(Duration::from_secs(10), finish(&w, r))
        .await
        .expect("A's gate never learned of it");
    assert_eq!(sends(&w), 1, "the tool ran");
    assert_eq!(
        rows(&w.pool).await,
        vec![("approved".to_string(), Some("channel".to_string()))],
        "{id}"
    );
}

#[tokio::test]
async fn deny_code_on_b_is_declined_on_a() {
    let (w, b) = wired().await;
    let (r, _id, _sha) = start(&w, "c1").await;
    let d = deps_of(&w, &b);
    let code = code_of(&w, 0);
    assert_eq!(
        code_cmd(&d, "c1", &alice(&w), &code, Decision::Deny).await,
        Ok("Denied.")
    );
    tokio::time::timeout(Duration::from_secs(10), finish(&w, r))
        .await
        .expect("A's gate never learned of it");
    assert_eq!(sends(&w), 0, "the tool did not run");
    assert_eq!(rows(&w.pool).await[0].0, "denied");
}

#[tokio::test]
async fn every_chat_failure_is_one_text_and_counts_one_failure() {
    let (w, b) = wired().await;
    let (r, id, _sha) = start(&w, "c1").await;
    let d = deps_of(&w, &b);
    let code = code_of(&w, 0);
    let bob = common::insert_user(&w.pool, "bob").await;
    let mut seen = Vec::new();
    // Wrong code, another conversation, another principal: each is the one error and one counted failure.
    let cases: [(&str, Owner, String); 3] = [
        ("c1", alice(&w), "ZZZZZZ".to_string()),
        ("other", alice(&w), code.clone()),
        ("c1", Owner::new(bob, "bob-native"), code.clone()),
    ];
    for (conv, owner, c) in &cases {
        let before = failures(&w).await;
        seen.push(code_cmd(&d, conv, owner, c, Decision::Approve).await);
        assert_eq!(failures(&w).await, before + 1, "one failure for {conv}");
    }
    // Expired (the row's deadline passed, the owner not yet moved it): the same failure.
    sqlx::query(
        "UPDATE approval_request SET expires_at = now() - interval '1 second' WHERE id = $1",
    )
    .bind(id)
    .execute(&w.pool)
    .await
    .unwrap();
    let before = failures(&w).await;
    seen.push(code_cmd(&d, "c1", &alice(&w), &code, Decision::Approve).await);
    assert_eq!(failures(&w).await, before + 1);
    assert!(seen.iter().all(|s| *s == Err(FAIL)), "{seen:?}");
    // Another thing that decided it first: already decided.
    sqlx::query("UPDATE approval_request SET expires_at = now() + interval '1 hour' WHERE id = $1")
        .bind(id)
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(
        code_cmd(&d, "c1", &alice(&w), &code, Decision::Deny).await,
        Ok("Denied.")
    );
    let before = failures(&w).await;
    assert_eq!(
        code_cmd(&d, "c1", &alice(&w), &code, Decision::Approve).await,
        Err(FAIL),
        "already decided"
    );
    assert_eq!(failures(&w).await, before + 1);
    finish(&w, r).await;
}

#[tokio::test]
async fn a_blocked_key_is_refused_even_for_a_correct_live_code() {
    let (w, b) = wired().await;
    let (r, id, _sha) = start(&w, "c1").await;
    let d = deps_of(&w, &b);
    let code = code_of(&w, 0);
    count_failures(&w, "c1", w.alice.0, code_attempt::MAX_FAILURES as i64).await;
    assert_eq!(
        code_cmd(&d, "c1", &alice(&w), &code, Decision::Approve).await,
        Err(FAIL),
        "blocked"
    );
    assert_eq!(
        rows(&w.pool).await[0].0,
        "pending",
        "{id}: the correct code decided nothing"
    );
    // Another conversation's key is its own.
    sqlx::query("DELETE FROM code_attempt")
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(
        code_cmd(&d, "c1", &alice(&w), &code, Decision::Approve).await,
        Ok("Approved.")
    );
    finish(&w, r).await;
}

/// A pending live row of the anonymous principal, owned by channel identity `subject`.
async fn anonymous_row(w: &W, subject: &str, code: &str) -> Uuid {
    let id = Uuid::new_v4();
    ar::insert(
        &w.pool,
        &NewApproval {
            id,
            principal: ANONYMOUS_PRINCIPAL,
            turn_id: "anon-turn".into(),
            channel_instance: CHAN.into(),
            conversation_ref: "room".into(),
            tool: "mail__send".into(),
            source: json!({}),
            reasons: json!([]),
            rewritten_by: None,
            arguments_sha256: "ab".repeat(32),
            rationale: None,
            expires_at: chrono::Utc::now() + chrono::Duration::from_std(HOUR).unwrap(),
            required_resources: None,
            channel_code_hash: Some(code_hash(code)),
            owner_subject: Some(subject.to_string()),
        },
    )
    .await
    .unwrap();
    id
}

#[tokio::test]
async fn a_wrong_subject_never_decides_an_anonymous_owners_approval() {
    let (w, b) = wired().await;
    let d = deps_of(&w, &b);
    let id = anonymous_row(&w, "native-1", "ABC234").await;
    let anon = |s: &str| Owner::new(PrincipalId(ANONYMOUS_PRINCIPAL), s);
    let in_room = |o: Owner| {
        let d = &d;
        async move { decide_code_result(d, (CHAN, "room"), &o, "ABC234", Decision::Approve).await }
    };
    assert_eq!(
        in_room(anon("native-2")).await,
        Err(FAIL),
        "another unlinked user of the conversation"
    );
    assert_eq!(
        ar::get(&w.pool, id).await.unwrap().unwrap().state,
        "pending"
    );
    assert_eq!(in_room(anon("native-1")).await, Ok("Approved."));
    assert_eq!(
        ar::get(&w.pool, id).await.unwrap().unwrap().state,
        "approved"
    );
}

#[tokio::test]
async fn anonymous_owners_are_never_counted_or_blocked() {
    let (w, b) = wired().await;
    let d = deps_of(&w, &b);
    let id = anonymous_row(&w, "native-1", "ABC234").await;
    let anon = Owner::new(PrincipalId(ANONYMOUS_PRINCIPAL), "native-1");
    for _ in 0..code_attempt::MAX_FAILURES + 2 {
        let r = decide_code_result(&d, (CHAN, "room"), &anon, "WRONG1", Decision::Approve).await;
        assert_eq!(r, Err(FAIL));
    }
    assert_eq!(failures(&w).await, 0, "no row was counted");
    assert_eq!(
        decide_code_result(&d, (CHAN, "room"), &anon, "ABC234", Decision::Approve).await,
        Ok("Approved."),
        "{id}"
    );
}

#[tokio::test]
async fn two_code_decisions_for_one_approval_on_b_and_c_have_one_winner() {
    let (w, b) = wired().await;
    let c = peer(&w).await;
    let (r, _id, _sha) = start(&w, "c1").await;
    let (db, dc) = (deps_of(&w, &b), deps_of(&w, &c));
    let code = code_of(&w, 0);
    let who = alice(&w);
    let (x, y) = tokio::join!(
        code_cmd(&db, "c1", &who, &code, Decision::Approve),
        code_cmd(&dc, "c1", &who, &code, Decision::Deny),
    );
    let got = [x, y];
    assert_eq!(
        got.iter().filter(|g| g.is_ok()).count(),
        1,
        "one winner: {got:?}"
    );
    assert!(
        got.contains(&Err(FAIL)),
        "the loser has the one failure text: {got:?}"
    );
    tokio::time::timeout(Duration::from_secs(10), finish(&w, r))
        .await
        .expect("A's gate never learned of it");
    assert_eq!(audit(&w.pool).await.len(), 1, "one audit row");
}

#[tokio::test]
async fn a_structured_control_on_b_decides_a_live_approval_of_a() {
    let (w, b) = wired().await;
    let (r, id, sha) = start(&w, "c1").await;
    let d = deps_of(&w, &b);
    let wrong = "0".repeat(64);
    assert!(
        !kubeclaw_coordinator::turn::approval_decide::decide_control(
            &d,
            CHAN,
            "c1",
            &alice(&w),
            &id.to_string(),
            &wrong,
            Decision::Approve
        )
        .await,
        "a wrong digest decides nothing"
    );
    assert!(
        kubeclaw_coordinator::turn::approval_decide::decide_control(
            &d,
            CHAN,
            "c1",
            &alice(&w),
            &id.to_string(),
            &sha,
            Decision::Approve
        )
        .await
    );
    tokio::time::timeout(Duration::from_secs(10), finish(&w, r))
        .await
        .expect("A's gate never learned of it");
    assert_eq!(sends(&w), 1);
}

/// Holds the approval row: the next writers of it queue behind this transaction.
async fn hold_row(w: &W, id: Uuid) -> sqlx::Transaction<'static, sqlx::Postgres> {
    let mut tx = w.pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM approval_request WHERE id = $1 FOR UPDATE")
        .bind(id)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx
}

#[tokio::test]
async fn a_code_decision_racing_expiry_on_a_has_one_winner() {
    for decider_first in [true, false] {
        // A four second deadline: long enough to queue the decider first, short enough to keep the test brief.
        let w = world_wired(
            vec![batch("c1"), done()],
            Duration::from_secs(4),
            Wiring {
                poll: HOUR,
                bus: true,
            },
        )
        .await;
        let b = peer(&w).await;
        let (r, id, _sha) = start(&w, "c1").await;
        let (d, who, code) = (
            std::sync::Arc::new(deps_of(&w, &b)),
            alice(&w),
            code_of(&w, 0),
        );
        let tx = hold_row(&w, id).await;
        let spawn_decider = || {
            let (d, who, code) = (d.clone(), Owner::new(w.alice, NATIVE), code.clone());
            tokio::spawn(async move { code_cmd(&d, "c1", &who, &code, Decision::Approve).await })
        };
        let _ = who;
        let decided = if decider_first {
            // The decider queues on the row first; the deadline passes; the owner's expiry write queues behind it.
            let h = spawn_decider();
            wait_blocked(&w.pool, 1).await;
            wait_blocked(&w.pool, 2).await;
            h
        } else {
            // The deadline passes with the row held: the expiry write queues first. A code lookup after the deadline finds nothing,
            // so the decider is refused without queueing at all.
            wait_blocked(&w.pool, 1).await;
            spawn_decider()
        };
        tx.rollback().await.unwrap();
        let got = decided.await.unwrap();
        tokio::time::timeout(Duration::from_secs(10), finish(&w, r))
            .await
            .expect("A's gate never finished");
        let audit = audit(&w.pool).await;
        assert_eq!(
            audit.len(),
            1,
            "one audit row, decider_first={decider_first}"
        );
        if decider_first {
            assert_eq!(got, Ok("Approved."));
            assert_eq!(
                rows(&w.pool).await,
                vec![("approved".to_string(), Some("channel".to_string()))]
            );
            assert_eq!(sends(&w), 1, "the decision won: the tool ran");
        } else {
            assert_eq!(got, Err(FAIL));
            assert_eq!(
                rows(&w.pool).await,
                vec![("expired".to_string(), Some("timeout".to_string()))]
            );
            assert_eq!(sends(&w), 0, "the deadline won");
        }
    }
}

#[tokio::test]
async fn no_failure_path_logs_the_code() {
    let log = common::shared_log_buf();
    let (w, b) = wired().await;
    let (r, _id, _sha) = start(&w, "c1").await;
    let d = deps_of(&w, &b);
    let code = code_of(&w, 0);
    let wrong = if code.starts_with('A') {
        "BBBBBB"
    } else {
        "AAAAAA"
    };
    // A wrong code, a blocked key, and a database failure while deciding: every path that logs, logs what it logs.
    assert_eq!(
        code_cmd(&d, "c1", &alice(&w), wrong, Decision::Approve).await,
        Err(FAIL)
    );
    sqlx::raw_sql(
        "CREATE FUNCTION refuse_approval_rows() RETURNS trigger AS $$ BEGIN RAISE EXCEPTION 'no approval rows'; END $$ LANGUAGE plpgsql; \
         CREATE TRIGGER refuse_approval_rows BEFORE INSERT ON authz_audit FOR EACH ROW \
         WHEN (NEW.resource LIKE 'approval:%') EXECUTE FUNCTION refuse_approval_rows();",
    )
    .execute(&w.pool)
    .await
    .unwrap();
    assert_eq!(
        code_cmd(&d, "c1", &alice(&w), &code, Decision::Approve).await,
        Err(FAIL),
        "the decision failed"
    );
    sqlx::raw_sql("DROP TRIGGER refuse_approval_rows ON authz_audit")
        .execute(&w.pool)
        .await
        .unwrap();
    count_failures(&w, "c1", w.alice.0, code_attempt::MAX_FAILURES as i64).await;
    assert_eq!(
        code_cmd(&d, "c1", &alice(&w), &code, Decision::Approve).await,
        Err(FAIL),
        "blocked"
    );
    sqlx::query("DELETE FROM code_attempt")
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(
        code_cmd(&d, "c1", &alice(&w), &code, Decision::Approve).await,
        Ok("Approved.")
    );
    tokio::time::timeout(Duration::from_secs(10), finish(&w, r))
        .await
        .expect("A's gate never learned of it");
    // A canary proves the capture is live, so the assertions below cannot pass vacuously.
    tracing::warn!("code-log-canary");
    let logs = String::from_utf8_lossy(&log.lock().unwrap()).into_owned();
    assert!(logs.contains("code-log-canary"), "the log capture is live");
    assert!(
        logs.contains("deciding an approval from the channel failed"),
        "the failure path did log: {logs}"
    );
    for secret in [code.as_str(), wrong] {
        assert!(!logs.contains(secret), "a code appears in the logs");
    }
}
