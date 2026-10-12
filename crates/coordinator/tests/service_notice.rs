//! Decision notices for dynamic services (secret backends spec 5.6): coordinator-authored, once, deferred while the adapter is offline.
mod common;

use std::sync::Arc;

use chrono::{Duration as Chrono, Utc};
use kubeclaw_coordinator::secrets::notice::{notice_text, run_notice_pass};
use kubeclaw_coordinator::{ConnectionRegistry, RegistryOutboundSink};
use kubeclaw_proto::channel::{coordinator_msg, CoordinatorMsg, Features};
use kubeclaw_store::service_notice::{due, enqueue, NoticeOutcome};
use sqlx::PgPool;
use tokio::sync::mpsc;
use uuid::Uuid;

const CHAN: &str = "chan-n";

struct W {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    owner: Uuid,
    service: Uuid,
    registry: Arc<ConnectionRegistry>,
    sink: Arc<RegistryOutboundSink>,
}

async fn world() -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    common::insert_channel(&pool, CHAN).await;
    let owner = common::insert_user(&pool, "alice").await.0;
    let service = Uuid::new_v4();
    sqlx::query("INSERT INTO service (id, name, owner_user_id, scope, host, port, path_prefix, position, status, origin_instance, origin_conversation, created_by, created_at, updated_at) VALUES ($1,'acme',$2,'per_user','api.acme.test',443,'','{\"type\":\"bearer\"}'::jsonb,'active',$3,'dm-1','test',now(),now())")
        .bind(service).bind(owner).bind(CHAN).execute(&pool).await.unwrap();
    let registry = Arc::new(ConnectionRegistry::new());
    let sink = Arc::new(RegistryOutboundSink::new(registry.clone()));
    W {
        pool,
        _g: g,
        owner,
        service,
        registry,
        sink,
    }
}

fn attach(w: &W) -> mpsc::Receiver<Result<CoordinatorMsg, tonic::Status>> {
    let (tx, rx) = mpsc::channel(16);
    w.registry
        .attach(CHAN.to_string(), Features::default(), tx, "h".to_string());
    rx
}

fn ends(rx: &mut mpsc::Receiver<Result<CoordinatorMsg, tonic::Status>>) -> Vec<String> {
    let mut out = Vec::new();
    while let Ok(m) = rx.try_recv() {
        if let Some(coordinator_msg::Payload::OutboundEnd(e)) = m.unwrap().payload {
            out.push(e.text);
        }
    }
    out
}

#[test]
fn notice_wording() {
    let a = notice_text(NoticeOutcome::Approved, "acme", "api.acme.test");
    assert!(
        a.contains("approved")
            && a.contains("**acme**")
            && a.contains("api.acme.test")
            && a.contains("/secret acme"),
        "{a}"
    );
    let r = notice_text(NoticeOutcome::Rejected, "acme", "api.acme.test");
    assert!(r.contains("rejected") && r.contains("**acme**"), "{r}");
    assert!(!r.contains("/secret"), "a rejected service cannot be keyed");
}

#[tokio::test]
async fn an_offline_adapter_defers_the_notice_and_it_is_sent_exactly_once_on_reconnect() {
    let w = world().await;
    enqueue(&w.pool, w.service, NoticeOutcome::Approved)
        .await
        .unwrap();
    // No live session: nothing is sent and the notice stays queued.
    assert_eq!(
        run_notice_pass(&w.pool, w.sink.as_ref(), Utc::now())
            .await
            .unwrap(),
        0
    );
    assert_eq!(due(&w.pool, 10).await.unwrap().len(), 1, "still pending");
    let mut rx = attach(&w);
    assert_eq!(
        run_notice_pass(&w.pool, w.sink.as_ref(), Utc::now())
            .await
            .unwrap(),
        1
    );
    let texts = ends(&mut rx);
    assert_eq!(texts.len(), 1, "exactly one notice");
    assert!(
        texts[0].contains("approved") && texts[0].contains("**acme**"),
        "{}",
        texts[0]
    );
    assert!(due(&w.pool, 10).await.unwrap().is_empty());
    assert_eq!(
        run_notice_pass(&w.pool, w.sink.as_ref(), Utc::now())
            .await
            .unwrap(),
        0,
        "never sent twice"
    );
    assert!(ends(&mut rx).is_empty());
}

#[tokio::test]
async fn a_notice_older_than_a_day_is_dropped_unsent() {
    let w = world().await;
    let mut rx = attach(&w);
    enqueue(&w.pool, w.service, NoticeOutcome::Approved)
        .await
        .unwrap();
    let later = Utc::now() + Chrono::hours(25);
    assert_eq!(
        run_notice_pass(&w.pool, w.sink.as_ref(), later)
            .await
            .unwrap(),
        0
    );
    assert!(ends(&mut rx).is_empty());
    assert!(
        due(&w.pool, 10).await.unwrap().is_empty(),
        "given up and removed"
    );
}

#[tokio::test]
async fn a_disabled_owner_or_a_service_without_an_origin_is_not_told_anything() {
    let w = world().await;
    let mut rx = attach(&w);
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(w.owner)
        .execute(&w.pool)
        .await
        .unwrap();
    enqueue(&w.pool, w.service, NoticeOutcome::Approved)
        .await
        .unwrap();
    assert_eq!(
        run_notice_pass(&w.pool, w.sink.as_ref(), Utc::now())
            .await
            .unwrap(),
        0
    );
    assert!(
        due(&w.pool, 10).await.unwrap().is_empty(),
        "dropped, not retried for ever"
    );
    assert!(ends(&mut rx).is_empty());

    sqlx::query(r#"UPDATE "user" SET status = 'active' WHERE id = $1"#)
        .bind(w.owner)
        .execute(&w.pool)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE service SET origin_instance = NULL, origin_conversation = NULL WHERE id = $1",
    )
    .bind(w.service)
    .execute(&w.pool)
    .await
    .unwrap();
    enqueue(&w.pool, w.service, NoticeOutcome::Rejected)
        .await
        .unwrap();
    assert_eq!(
        run_notice_pass(&w.pool, w.sink.as_ref(), Utc::now())
            .await
            .unwrap(),
        0
    );
    assert!(due(&w.pool, 10).await.unwrap().is_empty());
    assert!(ends(&mut rx).is_empty());
}

/// The hook in Task 7's admin routes: approving or rejecting a PENDING service queues one notice; re-enabling a disabled one does not.
#[tokio::test]
async fn approving_and_rejecting_through_the_admin_api_queue_a_notice() {
    let w = world().await;
    let addr = common::spawn_admin_server(w.pool.clone()).await;
    let admin = common::insert_user(&w.pool, "root").await;
    // Log in as a local admin holding admin:services.
    let pw = "pw-notice-1";
    {
        use argon2::password_hash::rand_core::OsRng;
        use argon2::password_hash::{PasswordHasher, SaltString};
        let salt = SaltString::generate(&mut OsRng);
        let hash = argon2::Argon2::default()
            .hash_password(pw.as_bytes(), &salt)
            .unwrap()
            .to_string();
        sqlx::query(r#"UPDATE "user" SET password_hash = $2 WHERE id = $1"#)
            .bind(admin.0)
            .bind(hash)
            .execute(&w.pool)
            .await
            .unwrap();
    }
    common::grant_role(
        &w.pool,
        "user",
        &admin.0.to_string(),
        "admin",
        "admin:services",
    )
    .await;
    let token = common::http_login(addr, "root", pw).await;
    let http = reqwest::Client::new();

    let pending = Uuid::new_v4();
    sqlx::query("INSERT INTO service (id, name, owner_user_id, scope, host, port, path_prefix, position, status, origin_instance, origin_conversation, created_by, created_at, updated_at) VALUES ($1,'later',$2,'per_user','api.acme.test',443,'','{\"type\":\"bearer\"}'::jsonb,'pending',$3,'dm-1','test',now(),now())")
        .bind(pending).bind(w.owner).bind(CHAN).execute(&w.pool).await.unwrap();
    let r = http
        .post(format!("http://{addr}/admin/services/{pending}/approve"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert!(r.status().is_success(), "{}", r.status());
    let n = due(&w.pool, 10).await.unwrap();
    assert_eq!(n.len(), 1);
    assert_eq!(
        (n[0].service_id, n[0].outcome),
        (pending, NoticeOutcome::Approved)
    );

    // Disable then re-approve the SAME service: it was not pending, so no new notice (the first was already queued; clear it to see).
    kubeclaw_store::service_notice::claim(&w.pool, pending)
        .await
        .unwrap();
    http.post(format!("http://{addr}/admin/services/{pending}/disable"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    http.post(format!("http://{addr}/admin/services/{pending}/approve"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert!(
        due(&w.pool, 10).await.unwrap().is_empty(),
        "re-enabling is not a decision on a request"
    );

    let other = Uuid::new_v4();
    sqlx::query("INSERT INTO service (id, name, owner_user_id, scope, host, port, path_prefix, position, status, origin_instance, origin_conversation, created_by, created_at, updated_at) VALUES ($1,'nope',$2,'per_user','api.acme.test',443,'','{\"type\":\"bearer\"}'::jsonb,'pending',$3,'dm-1','test',now(),now())")
        .bind(other).bind(w.owner).bind(CHAN).execute(&w.pool).await.unwrap();
    let r = http
        .post(format!("http://{addr}/admin/services/{other}/reject"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert!(r.status().is_success(), "{}", r.status());
    let n = due(&w.pool, 10).await.unwrap();
    assert_eq!(
        (n[0].service_id, n[0].outcome),
        (other, NoticeOutcome::Rejected)
    );
}
