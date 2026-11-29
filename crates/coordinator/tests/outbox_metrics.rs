//! Runtime-visibility V7: one sampler pass reads each store outbox's backlog into the gauges.
use kubeclaw_coordinator::outbox_metrics::{render, sample_once, OUTBOXES};
use kubeclaw_store::hook_notice::{self as hn, NewNotice};
use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
use uuid::Uuid;

fn line(out: &str, family: &str, outbox: &str) -> Option<f64> {
    let prefix = format!("{family}{{outbox=\"{outbox}\"}} ");
    out.lines()
        .find_map(|l| l.strip_prefix(prefix.as_str()))
        .map(|v| v.parse().unwrap())
}

fn rendered() -> String {
    let mut out = String::new();
    render(&mut out);
    out
}

#[tokio::test]
async fn one_pass_sets_the_gauges_for_every_outbox() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    assert!(sample_once(&pool).await.is_empty());
    let out = rendered();
    for o in OUTBOXES {
        assert_eq!(
            line(&out, "kubeclaw_outbox_backlog", o),
            Some(0.0),
            "{o}: {out}"
        );
        assert_eq!(
            line(&out, "kubeclaw_outbox_oldest_age_seconds", o),
            Some(0.0),
            "{o}: {out}"
        );
    }
    for o in ["channel_outbound", "lifecycle", "task_event"] {
        assert_eq!(
            line(&out, "kubeclaw_outbox_gave_up", o),
            Some(0.0),
            "{o}: {out}"
        );
    }
    for o in ["hook_notice", "service_notice", "approval_notice"] {
        assert_eq!(
            line(&out, "kubeclaw_outbox_gave_up", o),
            None,
            "{o} has no give-up gauge: {out}"
        );
    }

    // A hook notice and a lifecycle event (needs a declaring capability).
    insert_channel(&pool, "c1", "none").await;
    let alice = insert_user(&pool, "alice", None, "active").await;
    let notice = |key: &str| NewNotice {
        principal: alice,
        capability: "cap".into(),
        hook: "kubeclaw/on_tool_result".into(),
        channel_instance: "c1".into(),
        conversation_ref: "room".into(),
        turn_ref: Some(Uuid::new_v4().to_string()),
        text: "hi".into(),
        dedupe_key: key.into(),
    };
    hn::enqueue(&pool, &[notice("k1"), notice("k2")])
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks) \
         VALUES ('cap', 'registry.example/cap@sha256:' || repeat('0', 64), 'http://cap:8080/mcp', '{}'::text[], \
                 ARRAY['kubeclaw/on_principal_disabled'])",
    )
    .execute(&pool)
    .await
    .unwrap();
    let mut tx = pool.begin().await.unwrap();
    kubeclaw_store::lifecycle_outbox::enqueue_in_tx(&mut tx, alice, "disabled", chrono::Utc::now())
        .await
        .unwrap();
    tx.commit().await.unwrap();

    assert!(sample_once(&pool).await.is_empty());
    let out = rendered();
    assert_eq!(
        line(&out, "kubeclaw_outbox_backlog", "hook_notice"),
        Some(2.0),
        "{out}"
    );
    assert_eq!(
        line(&out, "kubeclaw_outbox_backlog", "lifecycle"),
        Some(1.0),
        "{out}"
    );
    assert_eq!(
        line(&out, "kubeclaw_outbox_backlog", "task_event"),
        Some(0.0),
        "{out}"
    );
    assert!(
        line(&out, "kubeclaw_outbox_oldest_age_seconds", "hook_notice").unwrap() >= 0.0,
        "{out}"
    );
    assert!(
        line(&out, "kubeclaw_outbox_oldest_age_seconds", "lifecycle").unwrap() >= 0.0,
        "{out}"
    );
}
