//! The approval lists read the stored rows (plan R8 task 5): a peer process "B" with an empty registry lists, details and decides the
//! approvals of the process "A" that runs the gated turn, and a read never writes.

mod common;

use std::time::Duration;

use common::approvals_world::*;
use common::done;
use serde_json::Value;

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

async fn list_on(b: &Peer, query: &str) -> Value {
    let r = b
        .http
        .get(format!("http://{}/v1/approvals{query}", b.addr))
        .bearer_auth(&b.token)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    r.json().await.unwrap()
}

fn ids(list: &Value) -> Vec<String> {
    list["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["id"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn a_list_on_b_shows_a_live_approval_of_a_and_hides_expired_and_resolved_ones() {
    let (w, b) = wired().await;
    let (r, id, sha) = start(&w, "c1").await;
    assert_eq!(
        ids(&list_on(&b, "?status=pending").await),
        vec![id.to_string()],
        "B's registry is empty; the row is listed"
    );
    let detail = b
        .http
        .get(format!("http://{}/v1/approvals/{id}", b.addr))
        .bearer_auth(&b.token)
        .send()
        .await
        .unwrap();
    let detail: Value = detail.json().await.unwrap();
    assert_eq!(detail["status"], "pending");
    assert!(
        detail.get("arguments").is_none(),
        "a foreign live approval's arguments exist only in the owner's memory: {detail}"
    );
    // Past its deadline the row is no longer listed as pending.
    sqlx::query("UPDATE approval_request SET expires_at = now() - interval '1 second'")
        .execute(&w.pool)
        .await
        .unwrap();
    assert!(
        ids(&list_on(&b, "?status=pending").await).is_empty(),
        "expired"
    );
    sqlx::query("UPDATE approval_request SET expires_at = now() + interval '1 hour'")
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(ids(&list_on(&b, "?status=pending").await).len(), 1);
    // The decision binds to the stored digest even though B holds no arguments.
    assert_eq!(b.decide(id, "approve", &"0".repeat(64)).await.0, 409);
    assert_eq!(b.decide(id, "approve", &sha).await.0, 200);
    assert!(
        ids(&list_on(&b, "?status=pending").await).is_empty(),
        "resolved"
    );
    finish(&w, r).await;
}

#[tokio::test]
async fn another_principal_does_not_see_the_approval_in_its_list() {
    let (w, _b) = wired().await;
    let (r, _id, _sha) = start(&w, "c1").await;
    let bob = common::insert_user(&w.pool, "bob").await;
    seed_password(&w.pool, bob).await;
    let token = common::http_login(w.addr, "bob", PASSWORD).await;
    let (code, v) = get_as(&w, &token, "/v1/approvals?status=pending").await;
    assert_eq!(code, 200);
    assert!(v["items"].as_array().unwrap().is_empty(), "{v}");
    let (_, mine) = get(&w, "/v1/approvals?status=pending").await;
    assert_eq!(mine["items"].as_array().unwrap().len(), 1);
    b_decide_cleanup(&w, r).await;
}

async fn b_decide_cleanup(w: &W, r: Running) {
    let id: uuid::Uuid = sqlx::query_scalar("SELECT id FROM approval_request")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    let sha: String = sqlx::query_scalar("SELECT arguments_sha256 FROM approval_request")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(decide(w, id, "deny", &sha).await.0, 200);
    finish(w, r).await;
}

#[tokio::test]
async fn row_view_reads_only() {
    let (w, b) = wired().await;
    let (r, id, sha) = start(&w, "c1").await;
    // A pending row 31 s past its deadline whose owner has not moved it: no read closes it.
    sqlx::query("UPDATE approval_request SET expires_at = now() - interval '31 seconds'")
        .execute(&w.pool)
        .await
        .unwrap();
    let before: i64 = sqlx::query_scalar("SELECT count(*) FROM approval_event")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    for path in [
        format!("/v1/approvals/{id}"),
        "/v1/approvals".to_string(),
        "/v1/approvals?status=pending".to_string(),
    ] {
        let (code, _) = get(&w, &path).await;
        assert_eq!(code, 200, "{path}");
    }
    let _ = list_on(&b, "").await;
    let state: String = sqlx::query_scalar("SELECT state FROM approval_request WHERE id = $1")
        .bind(id)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(state, "pending", "a read closed nothing");
    let after: i64 = sqlx::query_scalar("SELECT count(*) FROM approval_event")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(before, after, "and wrote no event");
    // The turn's own expiry or a decision ends it; here the decider is refused (past its deadline) and the gate times out by itself.
    assert_eq!(decide(&w, id, "approve", &sha).await.0, 409);
    let _ = r;
}

/// Holds the approval row: the next writers of it queue behind this transaction.
async fn hold_row(w: &W, id: uuid::Uuid) -> sqlx::Transaction<'static, sqlx::Postgres> {
    let mut tx = w.pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM approval_request WHERE id = $1 FOR UPDATE")
        .bind(id)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx
}

#[tokio::test]
async fn a_database_error_while_deciding_leaves_the_approval_pending() {
    let (w, b) = wired().await;
    let (r, id, sha) = start(&w, "c1").await;
    // Only approval audit rows fail: the decision and its audit row are one transaction, so the decision fails with it.
    sqlx::raw_sql(
        "CREATE FUNCTION refuse_approval_rows() RETURNS trigger AS $$ BEGIN RAISE EXCEPTION 'no approval rows'; END $$ LANGUAGE plpgsql; \
         CREATE TRIGGER refuse_approval_rows BEFORE INSERT ON authz_audit FOR EACH ROW \
         WHEN (NEW.resource LIKE 'approval:%') EXECUTE FUNCTION refuse_approval_rows();",
    )
    .execute(&w.pool)
    .await
    .unwrap();
    let (status, v) = b.decide(id, "approve", &sha).await;
    assert_eq!(status, 500, "{v}");
    let state: String = sqlx::query_scalar("SELECT state FROM approval_request WHERE id = $1")
        .bind(id)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(state, "pending", "the failed decision changed nothing");
    assert!(
        w.deps.turn_control.approvals().get(id).is_some(),
        "A's gate is still waiting"
    );
    assert!(
        events_of(&w.pool, id)
            .await
            .iter()
            .all(|(k, _)| k != "resolved"),
        "and nothing was announced"
    );
    // The fault clears: the same decision now commits and the turn finishes.
    sqlx::raw_sql("DROP TRIGGER refuse_approval_rows ON authz_audit")
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(b.decide(id, "approve", &sha).await.0, 200);
    tokio::time::timeout(Duration::from_secs(10), finish(&w, r))
        .await
        .expect("A's gate never learned of it");
}

#[tokio::test]
async fn an_approve_and_a_deny_racing_on_b_and_c_have_one_winner() {
    let (w, b) = wired().await;
    let c = peer(&w).await;
    let admin = admin_with(&w, "op", "admin").await;
    let (r, id, sha) = start(&w, "c1").await;
    // Both deciders queue behind a held row lock (seen in `pg_locks`), then are released together.
    let tx = hold_row(&w, id).await;
    let release = async {
        wait_blocked(&w.pool, 2).await;
        tx.rollback().await.unwrap();
    };
    let ((approve, deny), ()) = tokio::join!(
        async { tokio::join!(b.decide(id, "approve", &sha), c.admin_deny(&admin, id)) },
        release
    );
    let (won, lost, state) = if approve.0 == 200 {
        (&approve, &deny, "approved")
    } else {
        (&deny, &approve, "denied")
    };
    assert_eq!(
        (won.0, won.1["status"].as_str()),
        (200, Some(state)),
        "{won:?}"
    );
    assert_eq!(
        (lost.0, lost.1["code"].as_str(), lost.1["status"].as_str()),
        (409, Some("not_pending"), Some(state)),
        "the loser names the winner's state: {lost:?}"
    );
    assert_eq!(audit(&w.pool).await.len(), 1, "one audit row");
    assert_eq!(
        events_of(&w.pool, id)
            .await
            .iter()
            .filter(|(k, _)| k == "resolved")
            .count(),
        1,
        "one event"
    );
    tokio::time::timeout(Duration::from_secs(10), finish(&w, r))
        .await
        .expect("A's gate never learned of it");
}
