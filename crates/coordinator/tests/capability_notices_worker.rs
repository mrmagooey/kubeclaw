//! The worker's checks for `direct` notice rows: a row is sent only while the user's grant, scope, destination and the
//! capability's manifest all still hold, and is deleted otherwise. Real Postgres, the real sink over an in-process registry.
mod common;

use std::sync::Arc;

use kubeclaw_coordinator::hook_notice::run_hook_notice_pass;
use kubeclaw_coordinator::{ConnectionRegistry, RegistryOutboundSink};
use kubeclaw_policy::{
    AuthzRequest, Decision, DecisionContext, PermissionSet, PolicyEngine, SqlPolicyEngine,
};
use kubeclaw_proto::channel::{coordinator_msg, CoordinatorMsg, Features, OutboundOrigin};
use kubeclaw_store::hook_notice::{
    direct_dedupe_key, enqueue, enqueue_direct, DirectOutcome, NewNotice,
};
use kubeclaw_store::{notice_grant, ChannelInstanceId, PrincipalId};
use sqlx::PgPool;
use tokio::sync::mpsc;
use uuid::Uuid;

const CHAN: &str = "chan-d";
const CAP: &str = "echo";

struct W {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    registry: Arc<ConnectionRegistry>,
    sink: Arc<RegistryOutboundSink>,
    policy: SqlPolicyEngine,
    alice: Uuid,
    bob: Uuid,
}

async fn give_scope(pool: &PgPool, user: Uuid, instance: &str) {
    common::grant_role(pool, "user", &user.to_string(), "invoke", "capability:echo").await;
    common::grant_role(
        pool,
        "channel_instance",
        instance,
        "invoke",
        "capability:echo",
    )
    .await;
}

async fn world() -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    common::insert_channel(&pool, CHAN).await;
    common::seed_capability_with_uses(
        &pool,
        CAP,
        "http://echo.invalid",
        serde_json::json!({"notices": true}),
    )
    .await;
    let alice = common::insert_user(&pool, "alice").await.0;
    let bob = common::insert_user(&pool, "bob").await.0;
    kubeclaw_store::conversation::load_or_create_conversation(&pool, CHAN, "room")
        .await
        .unwrap();
    for u in [alice, bob] {
        give_scope(&pool, u, CHAN).await;
        notice_grant::grant(&pool, u, CAP, CHAN, "room")
            .await
            .unwrap();
    }
    let registry = Arc::new(ConnectionRegistry::new());
    let sink = Arc::new(RegistryOutboundSink::new(registry.clone()));
    let policy = SqlPolicyEngine::new(pool.clone());
    W {
        pool,
        _g: g,
        registry,
        sink,
        policy,
        alice,
        bob,
    }
}

fn attach(w: &W, instance: &str) -> mpsc::Receiver<Result<CoordinatorMsg, tonic::Status>> {
    let (tx, rx) = mpsc::channel(64);
    w.registry.attach(
        instance.to_string(),
        Features {
            tool_events: true,
            ..Default::default()
        },
        tx,
        "h".to_string(),
    );
    rx
}

/// `(text, origin)` of every End frame, in order.
fn ends(rx: &mut mpsc::Receiver<Result<CoordinatorMsg, tonic::Status>>) -> Vec<(String, i32)> {
    let mut origin = 0;
    let mut out = Vec::new();
    while let Ok(m) = rx.try_recv() {
        match m.unwrap().payload {
            Some(coordinator_msg::Payload::OutboundStart(s)) => origin = s.origin,
            Some(coordinator_msg::Payload::OutboundEnd(e)) => out.push((e.text, origin)),
            _ => {}
        }
    }
    out
}

fn direct(user: Uuid, instance: &str, conv: &str, key: &str, text: &str) -> NewNotice {
    NewNotice {
        principal: user,
        capability: CAP.into(),
        hook: "direct".into(),
        channel_instance: instance.into(),
        conversation_ref: conv.into(),
        turn_ref: None,
        text: text.into(),
        dedupe_key: direct_dedupe_key(CAP, user, key),
    }
}

async fn queue_direct(w: &W, n: NewNotice) {
    let mut tx = w.pool.begin().await.unwrap();
    assert_eq!(
        enqueue_direct(&mut tx, &n).await.unwrap(),
        DirectOutcome::Queued
    );
    tx.commit().await.unwrap();
}

async fn pass(w: &W) -> usize {
    run_hook_notice_pass(&w.pool, w.sink.as_ref(), &w.policy)
        .await
        .unwrap()
}

async fn rows_of(w: &W, user: Uuid) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM hook_notice WHERE principal = $1")
        .bind(user)
        .fetch_one(&w.pool)
        .await
        .unwrap()
}

/// Queues one direct row for alice (the subject) and one for bob (the control), runs `broken` between queueing and the pass, and
/// asserts alice's row was deleted and only bob's text went out.
async fn subject_is_dropped_control_is_sent(
    label: &str,
    instance: &str,
    conv: &str,
    broken: impl std::future::Future<Output = ()>,
    w: &W,
) {
    let mut rx = attach(w, CHAN);
    let _other = (instance != CHAN).then(|| attach(w, instance));
    queue_direct(w, direct(w.alice, instance, conv, "k", "subject")).await;
    queue_direct(w, direct(w.bob, CHAN, "room", "k", "control")).await;
    broken.await;
    assert_eq!(pass(w).await, 1, "{label}: only the control is sent");
    let got = ends(&mut rx);
    assert_eq!(
        got,
        [(
            "echo: control".to_string(),
            OutboundOrigin::OriginUnsolicited as i32
        )],
        "{label}"
    );
    assert_eq!(
        rows_of(w, w.alice).await,
        0,
        "{label}: the subject's row was deleted"
    );
    assert_eq!(
        rows_of(w, w.bob).await,
        1,
        "{label}: the control row stays, marked sent"
    );
}

#[tokio::test]
async fn a_direct_row_with_a_live_grant_is_sent_as_an_unsolicited_end_with_the_wire_text() {
    let w = world().await;
    let mut rx = attach(&w, CHAN);
    queue_direct(
        &w,
        direct(w.alice, CHAN, "room", "k", "scan found 3 issues"),
    )
    .await;
    assert_eq!(pass(&w).await, 1);
    assert_eq!(
        ends(&mut rx),
        [(
            "echo: scan found 3 issues".to_string(),
            OutboundOrigin::OriginUnsolicited as i32
        )]
    );
    let sent: i64 =
        sqlx::query_scalar("SELECT count(*) FROM hook_notice WHERE sent_at IS NOT NULL")
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(sent, 1);
}

#[tokio::test]
async fn a_revoked_grant_drops_the_row() {
    let w = world().await;
    let p = w.pool.clone();
    let a = w.alice;
    subject_is_dropped_control_is_sent(
        "revoked",
        CHAN,
        "room",
        async move {
            notice_grant::revoke(&p, a, Some(CAP), "self")
                .await
                .unwrap();
        },
        &w,
    )
    .await;
}

#[tokio::test]
async fn an_expired_grant_drops_the_row() {
    let w = world().await;
    let p = w.pool.clone();
    let a = w.alice;
    subject_is_dropped_control_is_sent(
        "expired",
        CHAN,
        "room",
        async move {
            sqlx::query("UPDATE notice_grant SET created_at = now() - interval '2 days', expires_at = now() - interval '1 day' WHERE principal = $1")
                .bind(a)
                .execute(&p)
                .await
                .unwrap();
        },
        &w,
    )
    .await;
}

#[tokio::test]
async fn a_grant_moved_to_another_conversation_drops_the_row() {
    let w = world().await;
    kubeclaw_store::conversation::load_or_create_conversation(&w.pool, CHAN, "room2")
        .await
        .unwrap();
    let p = w.pool.clone();
    let a = w.alice;
    subject_is_dropped_control_is_sent(
        "moved",
        CHAN,
        "room",
        async move {
            notice_grant::grant(&p, a, CAP, CHAN, "room2")
                .await
                .unwrap();
        },
        &w,
    )
    .await;
}

#[tokio::test]
async fn a_destination_instance_that_is_gone_drops_the_row() {
    let w = world().await;
    // a live adapter session and full scope for an instance that has no channel_instance row
    give_scope(&w.pool, w.alice, "ghost").await;
    notice_grant::grant(&w.pool, w.alice, CAP, "ghost", "room")
        .await
        .unwrap();
    subject_is_dropped_control_is_sent("instance gone", "ghost", "room", async {}, &w).await;
}

#[tokio::test]
async fn a_conversation_that_is_gone_drops_the_row() {
    let w = world().await;
    notice_grant::grant(&w.pool, w.alice, CAP, CHAN, "never-created")
        .await
        .unwrap();
    subject_is_dropped_control_is_sent("conversation gone", CHAN, "never-created", async {}, &w)
        .await;
}

#[tokio::test]
async fn a_disabled_user_drops_the_row() {
    let w = world().await;
    let p = w.pool.clone();
    let a = w.alice;
    subject_is_dropped_control_is_sent(
        "disabled",
        CHAN,
        "room",
        async move {
            sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
                .bind(a)
                .execute(&p)
                .await
                .unwrap();
        },
        &w,
    )
    .await;
}

#[tokio::test]
async fn a_manifest_that_no_longer_declares_notices_drops_the_row() {
    let w = world().await;
    // the control is another capability's row so the flag change does not touch it
    let mut rx = attach(&w, CHAN);
    common::seed_capability_with_uses(
        &w.pool,
        "other",
        "http://other.invalid",
        serde_json::json!({"notices": true}),
    )
    .await;
    common::grant_role(
        &w.pool,
        "user",
        &w.bob.to_string(),
        "invoke",
        "capability:other",
    )
    .await;
    common::grant_role(
        &w.pool,
        "channel_instance",
        CHAN,
        "invoke",
        "capability:other",
    )
    .await;
    notice_grant::grant(&w.pool, w.bob, "other", CHAN, "room")
        .await
        .unwrap();
    queue_direct(&w, direct(w.alice, CHAN, "room", "k", "subject")).await;
    let mut ctl = direct(w.bob, CHAN, "room", "k", "control");
    ctl.capability = "other".into();
    ctl.dedupe_key = direct_dedupe_key("other", w.bob, "k");
    queue_direct(&w, ctl).await;
    sqlx::query("UPDATE capability_manifest SET uses = '{}'::jsonb WHERE name = 'echo'")
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(pass(&w).await, 1);
    assert_eq!(ends(&mut rx).len(), 1);
    assert_eq!(rows_of(&w, w.alice).await, 0);
}

#[tokio::test]
async fn a_deleted_capability_drops_the_row() {
    let w = world().await;
    let p = w.pool.clone();
    let mut rx = attach(&w, CHAN);
    queue_direct(&w, direct(w.alice, CHAN, "room", "k", "subject")).await;
    // the control row is a hook row (no direct checks), so deleting the capability only affects the direct row
    let hook = NewNotice {
        hook: "kubeclaw/on_tool_result".into(),
        dedupe_key: "ctl".into(),
        principal: w.bob,
        ..direct(w.bob, CHAN, "room", "k", "control")
    };
    enqueue(&w.pool, &[hook]).await.unwrap();
    sqlx::query("DELETE FROM capability_manifest WHERE name = 'echo'")
        .execute(&p)
        .await
        .unwrap();
    assert_eq!(pass(&w).await, 1);
    assert_eq!(ends(&mut rx).len(), 1);
    assert_eq!(rows_of(&w, w.alice).await, 0);
}

#[tokio::test]
async fn a_lost_scope_drops_the_row() {
    let w = world().await;
    let p = w.pool.clone();
    let a = w.alice.to_string();
    subject_is_dropped_control_is_sent(
        "scope lost",
        CHAN,
        "room",
        async move {
            sqlx::query("DELETE FROM role_binding WHERE subject_kind = 'user' AND subject_id = $1")
                .bind(a)
                .execute(&p)
                .await
                .unwrap();
        },
        &w,
    )
    .await;
}

#[tokio::test]
async fn a_later_grant_does_not_revive_a_deleted_row() {
    let w = world().await;
    let mut rx = attach(&w, CHAN);
    queue_direct(&w, direct(w.alice, CHAN, "room", "k", "old")).await;
    notice_grant::revoke(&w.pool, w.alice, Some(CAP), "self")
        .await
        .unwrap();
    assert_eq!(pass(&w).await, 0);
    assert_eq!(rows_of(&w, w.alice).await, 0);
    notice_grant::grant(&w.pool, w.alice, CAP, CHAN, "room")
        .await
        .unwrap();
    assert_eq!(pass(&w).await, 0);
    assert!(ends(&mut rx).is_empty());
}

/// Delegates to the real engine except `decision_context`, which fails like a database outage.
struct DownContext(SqlPolicyEngine);

#[async_trait::async_trait]
impl PolicyEngine for DownContext {
    async fn authorize(&self, req: &AuthzRequest) -> anyhow::Result<Decision> {
        self.0.authorize(req).await
    }
    async fn effective_grants(&self, p: PrincipalId) -> anyhow::Result<PermissionSet> {
        self.0.effective_grants(p).await
    }
    async fn decision_context(
        &self,
        _p: PrincipalId,
        _c: Option<&ChannelInstanceId>,
    ) -> anyhow::Result<DecisionContext> {
        anyhow::bail!("simulated database outage")
    }
}

#[tokio::test]
async fn a_policy_error_leaves_the_row_and_a_later_pass_sends_it() {
    let w = world().await;
    let mut rx = attach(&w, CHAN);
    queue_direct(&w, direct(w.alice, CHAN, "room", "k", "later")).await;
    let down = DownContext(SqlPolicyEngine::new(w.pool.clone()));
    assert_eq!(
        run_hook_notice_pass(&w.pool, w.sink.as_ref(), &down)
            .await
            .unwrap(),
        0,
        "nothing is sent on an error"
    );
    assert!(ends(&mut rx).is_empty());
    let (n, sent): (i64, i64) = sqlx::query_as("SELECT count(*), count(sent_at) FROM hook_notice")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!((n, sent), (1, 0), "the row stays unsent");
    assert_eq!(pass(&w).await, 1);
    assert_eq!(ends(&mut rx).len(), 1);
}

#[tokio::test]
async fn an_offline_instance_waits_and_expired_grants_are_pruned() {
    let w = world().await;
    queue_direct(&w, direct(w.alice, CHAN, "room", "k", "wait")).await;
    assert_eq!(pass(&w).await, 0, "no live session: nothing is sent");
    assert_eq!(rows_of(&w, w.alice).await, 1);
    sqlx::query("UPDATE notice_grant SET created_at = now() - interval '2 days', expires_at = now() - interval '1 day' WHERE principal = $1")
        .bind(w.bob)
        .execute(&w.pool)
        .await
        .unwrap();
    pass(&w).await;
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM notice_grant")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(left, 1, "the expired grant was pruned, the active one kept");
    let mut rx = attach(&w, CHAN);
    assert_eq!(pass(&w).await, 1);
    assert_eq!(ends(&mut rx).len(), 1);
}

#[tokio::test]
async fn hook_rows_are_unaffected_and_are_not_given_the_direct_checks() {
    let w = world().await;
    let mut rx = attach(&w, CHAN);
    notice_grant::revoke(&w.pool, w.alice, None, "self")
        .await
        .unwrap();
    sqlx::query("UPDATE capability_manifest SET uses = '{}'::jsonb")
        .execute(&w.pool)
        .await
        .unwrap();
    let hook = NewNotice {
        hook: "kubeclaw/on_tool_result".into(),
        dedupe_key: "turn:t:h:echo".into(),
        ..direct(w.alice, CHAN, "room", "k", "from a hook")
    };
    enqueue(&w.pool, &[hook]).await.unwrap();
    assert_eq!(pass(&w).await, 1);
    assert_eq!(
        ends(&mut rx),
        [(
            "echo: from a hook".to_string(),
            OutboundOrigin::OriginUnsolicited as i32
        )]
    );
}

#[tokio::test]
async fn the_text_is_in_no_model_request_and_no_message_row() {
    let w = world().await;
    let mut rx = attach(&w, CHAN);
    queue_direct(&w, direct(w.alice, CHAN, "room", "k", "private words")).await;
    assert_eq!(pass(&w).await, 1);
    assert_eq!(ends(&mut rx).len(), 1);
    for table in ["message", "llm_usage"] {
        let n: i64 = sqlx::query_scalar(&format!("SELECT count(*) FROM {table}"))
            .fetch_one(&w.pool)
            .await
            .unwrap();
        assert_eq!(
            n, 0,
            "{table}: the worker makes no model call and stores no message"
        );
    }
}
