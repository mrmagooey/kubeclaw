//! Task 5 of the v2 activity view (docs/specs/2026-11-27-v2-activity.md sections 6.1-6.3 and erratum E5): the user activity API on
//! the admin listener, `GET /v1/activity/turns`, `GET /v1/activity/turns/:turn_id` and the `GET /v1/activity/events` stream. Most
//! entries are opened straight on the hub; the approval tests run real gated turns over the approvals world.

mod common;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use common::activity_world::*;
use common::approvals_world::{batch, decide, finish, start, HANG};
use common::done;
use kubeclaw_coordinator::activity::event::{Outcome, RefusedBy};
use kubeclaw_coordinator::activity::{ActivityConfig, ActivityHub, EntryKind, RunLabel};
use kubeclaw_coordinator::turn::failure::FailureCode;
use serde_json::{json, Value};
use uuid::Uuid;

fn seq_of(id: &str) -> u64 {
    id.rsplit_once('-').unwrap().1.parse().unwrap()
}

fn kinds(events: &Value) -> Vec<String> {
    events
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["kind"].as_str().unwrap().to_string())
        .collect()
}

async fn turns(aw: &AW, bearer: &str) -> Vec<Value> {
    let (status, v) = get_as(aw, bearer, "/v1/activity/turns").await;
    assert_eq!(status, 200, "{v}");
    v["items"].as_array().unwrap().clone()
}

// ---------------------------------------------------------------------------------------------------------- routes and auth

#[tokio::test]
async fn disabled_hub_answers_404_activity_disabled_before_auth() {
    let hub = ActivityHub::new(ActivityConfig {
        enabled: false,
        ..Default::default()
    });
    let aw = world_with(Some(hub), vec![], |s| s).await;
    for path in [
        "/v1/activity/turns",
        "/v1/activity/turns/t1",
        "/v1/activity/events",
        "/v1/activity/turns?bogus=1",
        "/v1/activity/turns?limit=abc",
        "/v1/activity/events?bogus=1",
    ] {
        let (status, body) = get_raw(&aw, None, path).await;
        assert_eq!(status, 404, "{path}");
        let v: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["code"], "activity_disabled", "{path}");
    }
}

#[tokio::test]
async fn malformed_query_without_token_is_401() {
    let aw = world().await;
    for path in [
        "/v1/activity/turns?bogus=1",
        "/v1/activity/turns?limit=abc",
        "/v1/activity/events?bogus=1",
    ] {
        let (status, _) = get_raw(&aw, None, path).await;
        assert_eq!(status, 401, "{path}");
    }
    let (status, v) = get_as(&aw, &aw.w.token, "/v1/activity/turns?bogus=1").await;
    assert_eq!((status, v["code"].as_str()), (400, Some("invalid_query")));
    let (status, v) = get_as(&aw, &aw.w.token, "/v1/activity/events?bogus=1").await;
    assert_eq!((status, v["code"].as_str()), (400, Some("invalid_query")));
}

#[tokio::test]
async fn api_key_gets_403_session_required() {
    let aw = world().await;
    let key = mint_key(&aw, "k").await;
    for path in ["/v1/activity/turns", "/v1/activity/turns/t1", "/v1/activity/events"] {
        let (status, v) = get_as(&aw, &key, path).await;
        assert_eq!((status, v["code"].as_str()), (403, Some("session_required")), "{path}");
    }
}

#[tokio::test]
async fn no_token_401() {
    let aw = world().await;
    for path in ["/v1/activity/turns", "/v1/activity/turns/t1", "/v1/activity/events"] {
        let (status, _) = get_raw(&aw, None, path).await;
        assert_eq!(status, 401, "{path}");
        let (status, _) = get_raw(&aw, Some("nonsense"), path).await;
        assert_eq!(status, 401, "{path}");
    }
}

#[tokio::test]
async fn anonymous_principal_401() {
    let aw = world().await;
    let anon = kubeclaw_store::PrincipalId(kubeclaw_store::ANONYMOUS_PRINCIPAL);
    let name: String = sqlx::query_scalar(r#"SELECT username FROM "user" WHERE id = $1"#)
        .bind(anon.0)
        .fetch_one(&aw.w.pool)
        .await
        .unwrap();
    sqlx::query(r#"UPDATE "user" SET status = 'active' WHERE id = $1"#)
        .bind(anon.0)
        .execute(&aw.w.pool)
        .await
        .unwrap();
    common::approvals_world::seed_password(&aw.w.pool, anon).await;
    let token = common::http_login(aw.w.addr, &name, common::approvals_world::PASSWORD).await;
    for path in ["/v1/activity/turns", "/v1/activity/events"] {
        let (status, _) = get_as(&aw, &token, path).await;
        assert_eq!(status, 401, "{path}");
    }
}

// ---------------------------------------------------------------------------------------------------------- GET

#[tokio::test]
async fn list_shows_own_turns_live_first() {
    let aw = world().await;
    let conv = Uuid::new_v4();
    let ended = open_entry(&aw, "t-ended", aw.w.alice, conv, false, false);
    tokio::time::sleep(Duration::from_millis(5)).await;
    let live1 = open_entry(&aw, "t-live1", aw.w.alice, conv, false, false);
    tokio::time::sleep(Duration::from_millis(5)).await;
    let live2 = open_entry(&aw, "t-live2", aw.w.alice, conv, false, false);
    let _bobs = open_entry(&aw, "t-bob", aw.bob, Uuid::new_v4(), false, false);
    ended.end(Outcome::Completed);
    let (status, v) = get_as(&aw, &aw.w.token, "/v1/activity/turns").await;
    assert_eq!(status, 200);
    assert_eq!(v["epoch"], aw.hub.epoch());
    let ids: Vec<&str> = v["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["turn_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["t-live2", "t-live1", "t-ended"]);
    assert_eq!(v["items"][0]["state"], "running");
    assert_eq!(v["items"][2]["outcome"], "completed");
    drop((live1, live2));
}

#[tokio::test]
async fn stranger_gets_404_identical_to_unknown() {
    let aw = world().await;
    let _t = open_entry(&aw, "t1", aw.w.alice, Uuid::new_v4(), true, true);
    let (s1, b1) = get_raw(&aw, Some(&aw.bob_token), "/v1/activity/turns/t1").await;
    let (s2, b2) = get_raw(&aw, Some(&aw.bob_token), "/v1/activity/turns/nope").await;
    assert_eq!((s1, s2), (404, 404));
    assert_eq!(b1, b2);
    assert!(turns(&aw, &aw.bob_token).await.is_empty());
}

#[tokio::test]
async fn admin_sees_others_at_detail_only_when_cap_on() {
    let aw = world().await;
    let conv = Uuid::new_v4();
    let _on = open_entry(&aw, "t-on", aw.w.alice, conv, true, false);
    let _off = open_entry(&aw, "t-off", aw.w.alice, conv, false, false);
    let items = turns(&aw, &aw.admin_token).await;
    let level = |id: &str| {
        items.iter().find(|i| i["turn_id"] == id).unwrap()["level"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert_eq!(level("t-on"), "detail");
    assert_eq!(level("t-off"), "status");
    // The owner sees the same levels.
    let items = turns(&aw, &aw.w.token).await;
    assert_eq!(items.len(), 2);
}

#[tokio::test]
async fn query_validation() {
    let aw = world().await;
    let _t = open_entry(&aw, "t1", aw.w.alice, Uuid::new_v4(), false, false);
    for q in ["limit=0", "limit=101", "limit=abc", "limit=-1", "bogus=1"] {
        let (status, _) = get_as(&aw, &aw.w.token, &format!("/v1/activity/turns?{q}")).await;
        assert_eq!(status, 400, "{q}");
    }
    let (status, v) = get_as(&aw, &aw.w.token, "/v1/activity/turns?conversation=not-a-uuid").await;
    assert_eq!((status, v["code"].as_str()), (400, Some("invalid_conversation")));
    let (status, v) = get_as(
        &aw,
        &aw.w.token,
        &format!("/v1/activity/turns?conversation={}", Uuid::new_v4()),
    )
    .await;
    assert_eq!(status, 200);
    assert!(v["items"].as_array().unwrap().is_empty());
    let (status, v) = get_as(&aw, &aw.w.token, "/v1/activity/turns?limit=100").await;
    assert_eq!((status, v["items"].as_array().unwrap().len()), (200, 1));
    let (status, v) = get_as(&aw, &aw.w.token, "/v1/activity/turns?limit=1").await;
    assert_eq!((status, v["items"].as_array().unwrap().len()), (200, 1));
}

#[tokio::test]
async fn list_limit_and_conversation_filter() {
    let aw = world().await;
    let (c1, c2) = (Uuid::new_v4(), Uuid::new_v4());
    let _a = open_entry(&aw, "a", aw.w.alice, c1, false, false);
    let _b = open_entry(&aw, "b", aw.w.alice, c2, false, false);
    let _c = open_entry(&aw, "c", aw.w.alice, c2, false, false);
    let (_, v) = get_as(&aw, &aw.w.token, &format!("/v1/activity/turns?conversation={c2}")).await;
    assert_eq!(v["items"].as_array().unwrap().len(), 2);
    let (_, v) = get_as(&aw, &aw.w.token, "/v1/activity/turns?limit=2").await;
    assert_eq!(v["items"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn turn_get_returns_projected_events_oldest_first_and_dropped() {
    let hub = ActivityHub::with_limits(ActivityConfig::default(), 4, 256, 32 * 1024 * 1024);
    let aw = world_with(Some(hub), vec![], |s| s).await;
    let t = open_entry(&aw, "t1", aw.w.alice, Uuid::new_v4(), true, false);
    tool_pair(&t, "c1", json!({"x": 1}));
    let (status, v) = get_as(&aw, &aw.w.token, "/v1/activity/turns/t1").await;
    assert_eq!(status, 200);
    assert_eq!(v["epoch"], aw.hub.epoch());
    assert_eq!(v["turn"]["turn_id"], "t1");
    assert_eq!(v["dropped"], 0);
    assert_eq!(kinds(&v["events"]), ["turn.started", "tool.started", "tool.finished"]);
    // More than the ring holds: the oldest are dropped and counted.
    tool_pair(&t, "c2", json!({}));
    tool_pair(&t, "c3", json!({}));
    let (_, v) = get_as(&aw, &aw.w.token, "/v1/activity/turns/t1").await;
    assert_eq!(v["events"].as_array().unwrap().len(), 4);
    assert_eq!(v["dropped"], 3);
    let seqs: Vec<u64> = v["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| seq_of(e["id"].as_str().unwrap()))
        .collect();
    assert!(seqs.windows(2).all(|w| w[0] < w[1]), "{seqs:?}");
    assert!(v["events"][0]["id"].as_str().unwrap().starts_with(aw.hub.epoch()));
}

#[tokio::test]
async fn status_level_has_no_detail_fields_and_detail_level_has_them() {
    let aw = world().await;
    let conv = Uuid::new_v4();
    let on = open_entry(&aw, "t-on", aw.w.alice, conv, true, false);
    let off = open_entry(&aw, "t-off", aw.w.alice, conv, false, false);
    tool_pair(&on, "c1", json!({"x": 1}));
    tool_pair(&off, "c1", json!({"x": 1}));
    let events = |v: &Value, kind: &str| {
        v["events"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["kind"] == kind)
            .unwrap()
            .clone()
    };
    let (_, with) = get_as(&aw, &aw.w.token, "/v1/activity/turns/t-on").await;
    let started = events(&with, "tool.started");
    assert_eq!(started["rationale"], "because");
    assert!(started["arguments_json"].is_string());
    assert_eq!(events(&with, "tool.finished")["result_text"], "result-text");
    assert_eq!(with["turn"]["level"], "detail");
    let (_, without) = get_as(&aw, &aw.w.token, "/v1/activity/turns/t-off").await;
    let started = events(&without, "tool.started");
    for f in ["rationale", "arguments_json", "arguments_truncated"] {
        assert!(started.get(f).is_none(), "{f}");
    }
    for f in ["result_text", "result_truncated"] {
        assert!(events(&without, "tool.finished").get(f).is_none(), "{f}");
    }
    assert_eq!(without["turn"]["level"], "status");
}

// ---------------------------------------------------------------------------------------------------------- access

async fn set_detail(aw: &AW, detail: bool) {
    sqlx::query("UPDATE channel_instance SET output = $2 WHERE id = $1")
        .bind(common::approvals_world::CHAN)
        .bind(json!({"activity_detail": detail, "activity_members": false}))
        .execute(&aw.w.pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn approval_id_owner_only() {
    let aw = world_with(None, vec![batch("c1"), done()], |s| s).await;
    set_detail(&aw, true).await;
    let (run, id, sha) = start(&aw.w, "c1").await;
    let items = turns(&aw, &aw.w.token).await;
    let turn_id = items[0]["turn_id"].as_str().unwrap().to_string();
    let path = format!("/v1/activity/turns/{turn_id}");
    let pending = |v: &Value| {
        v["events"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["kind"] == "approval.pending")
            .cloned()
            .expect("approval.pending")
    };
    let (_, owner) = get_as(&aw, &aw.w.token, &path).await;
    assert_eq!(pending(&owner)["approval_id"], id.to_string());
    let (status, admin) = get_as(&aw, &aw.admin_token, &path).await;
    assert_eq!(status, 200);
    assert_eq!(admin["turn"]["level"], "detail");
    assert!(pending(&admin).get("approval_id").is_none());
    assert_eq!(decide(&aw.w, id, "approve", &sha).await.0, 200);
    finish(&aw.w, run).await;
}

#[tokio::test]
async fn approval_pending_resolved_pair() {
    let aw = world_with(None, vec![batch("c1"), done()], |s| s).await;
    let (run, id, sha) = start(&aw.w, "c1").await;
    let turn_id = turns(&aw, &aw.w.token).await[0]["turn_id"].as_str().unwrap().to_string();
    let path = format!("/v1/activity/turns/{turn_id}");
    let (_, v) = get_as(&aw, &aw.w.token, &path).await;
    assert_eq!(v["turn"]["pending_approvals"], 1);
    assert_eq!(decide(&aw.w, id, "approve", &sha).await.0, 200);
    finish(&aw.w, run).await;
    let (_, v) = get_as(&aw, &aw.w.token, &path).await;
    let k = kinds(&v["events"]);
    let pending = k.iter().position(|k| k == "approval.pending").unwrap();
    let resolved = k.iter().position(|k| k == "approval.resolved").unwrap();
    assert!(pending < resolved, "{k:?}");
    let ev = &v["events"][resolved];
    assert_eq!((ev["state"].as_str(), ev["resolution"].as_str()), (Some("approved"), Some("api")));
    assert_eq!(v["turn"]["pending_approvals"], 0);
}

#[tokio::test]
async fn members_see_status_only() {
    let aw = world().await;
    let conv = Uuid::new_v4();
    let t = open_entry(&aw, "t1", aw.w.alice, conv, true, true);
    tool_pair(&t, "c1", json!({"x": 1}));
    let _off = open_entry(&aw, "t2", aw.w.alice, Uuid::new_v4(), true, false);
    aw.members.set(aw.bob, &[conv]);
    let items = turns(&aw, &aw.bob_token).await;
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["turn_id"], "t1");
    assert_eq!(items[0]["level"], "status");
    let (status, v) = get_as(&aw, &aw.bob_token, "/v1/activity/turns/t1").await;
    assert_eq!(status, 200);
    assert_eq!(v["turn"]["level"], "status");
    let started = v["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["kind"] == "tool.started")
        .unwrap();
    assert!(started.get("arguments_json").is_none() && started.get("rationale").is_none());
    // Members-allowed off: the entry does not exist for bob even in the same conversation.
    aw.members.set(aw.bob, &[conv, Uuid::new_v4()]);
    let (status, _) = get_as(&aw, &aw.bob_token, "/v1/activity/turns/t2").await;
    assert_eq!(status, 404);
    // A members-allowed entry bob is not a member of stays hidden.
    aw.members.set(aw.bob, &[]);
    let (status, _) = get_as(&aw, &aw.bob_token, "/v1/activity/turns/t1").await;
    assert_eq!(status, 404);
}

#[tokio::test]
async fn member_source_error_fails_closed() {
    let aw = world().await;
    let conv = Uuid::new_v4();
    let _t = open_entry(&aw, "t1", aw.w.alice, conv, true, true);
    aw.members.set(aw.bob, &[conv]);
    assert_eq!(turns(&aw, &aw.bob_token).await.len(), 1);
    aw.members.fail.store(true, Ordering::SeqCst);
    let (status, _) = get_as(&aw, &aw.bob_token, "/v1/activity/turns/t1").await;
    assert_eq!(status, 404);
    assert!(turns(&aw, &aw.bob_token).await.is_empty());
    // The owner does not depend on the roster.
    assert_eq!(turns(&aw, &aw.w.token).await.len(), 1);
}

#[tokio::test]
async fn admin_audit_row_written_once() {
    let aw = world().await;
    let conv = Uuid::new_v4();
    let _t1 = open_entry(&aw, "t1", aw.w.alice, conv, true, false);
    let _t2 = open_entry(&aw, "t2", aw.w.alice, conv, false, false);
    let _t3 = open_entry(&aw, "t3", aw.w.alice, conv, true, false);
    // The owner reads at detail: no row.
    assert_eq!(get_as(&aw, &aw.w.token, "/v1/activity/turns/t1").await.0, 200);
    assert!(activity_audit(&aw.w.pool).await.is_empty());
    // A status-level admin read: no row.
    assert_eq!(get_as(&aw, &aw.admin_token, "/v1/activity/turns/t2").await.0, 200);
    assert!(activity_audit(&aw.w.pool).await.is_empty());
    // GET twice: one row. The list alone writes none.
    turns(&aw, &aw.admin_token).await;
    assert!(activity_audit(&aw.w.pool).await.is_empty());
    for _ in 0..2 {
        assert_eq!(get_as(&aw, &aw.admin_token, "/v1/activity/turns/t1").await.0, 200);
    }
    let rows = activity_audit(&aw.w.pool).await;
    assert_eq!(
        rows,
        vec![(aw.admin.0, "read".into(), "activity:turn:t1".into(), "allow".into())]
    );
    // SSE: t1 is not audited again, t2 (status) never, t3 once; a live entry opened later once.
    let mut sse = Sse::open(&aw, &aw.admin_token, "", None).await.unwrap();
    let (name, _) = sse.event().await;
    assert_eq!(name, "snapshot");
    let _t4 = open_entry(&aw, "t4", aw.w.alice, conv, true, false);
    assert_eq!(sse.event().await.0, "turn.started");
    let rows = activity_audit(&aw.w.pool).await;
    let resources: Vec<&str> = rows.iter().map(|r| r.2.as_str()).collect();
    assert_eq!(resources, ["activity:turn:t1", "activity:turn:t3", "activity:turn:t4"]);
    assert!(rows.iter().all(|r| r.0 == aw.admin.0 && r.1 == "read" && r.3 == "allow"));
    // The owner's stream writes none.
    let mut own = Sse::open(&aw, &aw.w.token, "", None).await.unwrap();
    own.event().await;
    assert_eq!(activity_audit(&aw.w.pool).await.len(), 3);
}

#[tokio::test]
async fn admin_audit_row_written_once_on_the_replay_path() {
    let aw = world().await;
    let t1 = open_entry(&aw, "t1", aw.w.alice, Uuid::new_v4(), true, false);
    tool_pair(&t1, "a", json!({"x": 1}));
    assert!(activity_audit(&aw.w.pool).await.is_empty());
    // The admin resumes from before everything: the buffered detail events are replayed, and the first one audits.
    let last = format!("{}-0", aw.hub.epoch());
    let mut sse = Sse::open(&aw, &aw.admin_token, "", Some(&last)).await.unwrap();
    let mut names = vec![];
    for _ in 0..3 {
        let f = sse.next().await;
        assert_ne!(f.name, "snapshot", "a replay sends no snapshot");
        names.push(f.name);
    }
    assert_eq!(names, ["turn.started", "tool.started", "tool.finished"]);
    // A second resume and a live event add no row.
    let mut again = Sse::open(&aw, &aw.admin_token, "", Some(&last)).await.unwrap();
    for _ in 0..3 {
        again.next().await;
    }
    t1.tap().tool_started("b", Some(1), "echo__a", None, &json!({}));
    assert_eq!(sse.event().await.0, "tool.started");
    let rows = activity_audit(&aw.w.pool).await;
    assert_eq!(
        rows,
        vec![(aw.admin.0, "read".into(), "activity:turn:t1".into(), "allow".into())]
    );
}

// ---------------------------------------------------------------------------------------------------------- SSE

#[tokio::test]
async fn snapshot_then_live_tool_and_model_events() {
    let aw = world().await;
    let t = open_entry(&aw, "t1", aw.w.alice, Uuid::new_v4(), true, false);
    let _bob = open_entry(&aw, "t-bob", aw.bob, Uuid::new_v4(), true, false);
    let mut sse = Sse::open(&aw, &aw.w.token, "", None).await.unwrap();
    let (name, snap) = sse.event().await;
    assert_eq!(name, "snapshot");
    assert_eq!(snap["epoch"], aw.hub.epoch());
    assert_eq!(snap["items"].as_array().unwrap().len(), 1);
    assert_eq!(snap["items"][0]["turn_id"], "t1");
    let tap = t.tap();
    tap.tool_started("c1", Some(0), "echo__a", Some("why"), &json!({"x": 1}));
    let f = sse.next().await;
    assert_eq!(f.name, "tool.started");
    assert_eq!(f.data["kind"], "tool.started");
    assert_eq!(f.data["id"], f.id.clone().unwrap());
    assert!(f.id.unwrap().starts_with(aw.hub.epoch()));
    assert_eq!(f.data["rationale"], "why");
    {
        let _call = tap.model_call(1, "m");
    }
    assert_eq!(sse.event().await.0, "model.started");
    assert_eq!(sse.event().await.0, "model.finished");
    // Bob's events never reach alice.
    _bob.tap().tool_started("c9", None, "echo__a", None, &json!({}));
    tap.tool_finished("c1", Some(0), "echo__a", None, None, "r");
    assert_eq!(sse.event().await.0, "tool.finished");
}

#[tokio::test]
async fn turn_filter_limits_snapshot_and_live() {
    let aw = world().await;
    let conv = Uuid::new_v4();
    let t1 = open_entry(&aw, "t1", aw.w.alice, conv, false, false);
    let t2 = open_entry(&aw, "t2", aw.w.alice, conv, false, false);
    let mut sse = Sse::open(&aw, &aw.w.token, "turn=t1", None).await.unwrap();
    let (name, snap) = sse.event().await;
    assert_eq!(name, "snapshot");
    let items = snap["items"].as_array().unwrap();
    assert_eq!((items.len(), items[0]["turn_id"].as_str()), (1, Some("t1")));
    t2.tap().tool_started("c", None, "echo__a", None, &json!({}));
    t1.tap().tool_started("c", None, "echo__a", None, &json!({}));
    let (name, data) = sse.event().await;
    assert_eq!((name.as_str(), data["turn_id"].as_str()), ("tool.started", Some("t1")));
}

#[tokio::test]
async fn unknown_turn_filter_opens_empty_snapshot() {
    let aw = world().await;
    let _t = open_entry(&aw, "t1", aw.w.alice, Uuid::new_v4(), false, false);
    let _b = open_entry(&aw, "t-bob", aw.bob, Uuid::new_v4(), false, false);
    for turn in ["nope", "t-bob"] {
        let mut sse = Sse::open(&aw, &aw.w.token, &format!("turn={turn}"), None)
            .await
            .unwrap();
        let (name, snap) = sse.event().await;
        assert_eq!(name, "snapshot");
        assert!(snap["items"].as_array().unwrap().is_empty(), "{turn}");
    }
}

#[tokio::test]
async fn last_event_id_replays_in_seq_order_without_duplicates() {
    let aw = world().await;
    let conv = Uuid::new_v4();
    let t1 = open_entry(&aw, "t1", aw.w.alice, conv, false, false); // seq 1
    let t2 = open_entry(&aw, "t2", aw.w.alice, conv, false, false); // seq 2
    let _bob = open_entry(&aw, "t-bob", aw.bob, conv, false, false); // seq 3
    t1.tap().tool_started("a", None, "echo__a", None, &json!({})); // 4
    t2.tap().tool_started("b", None, "echo__a", None, &json!({})); // 5
    _bob.tap().tool_started("x", None, "echo__a", None, &json!({})); // 6
    t1.tap().tool_finished("a", None, "echo__a", None, None, ""); // 7
    let last = format!("{}-2", aw.hub.epoch());
    let mut sse = Sse::open(&aw, &aw.w.token, "", Some(&last)).await.unwrap();
    let mut ids = vec![];
    for _ in 0..3 {
        let f = sse.next().await;
        assert_ne!(f.name, "snapshot", "a replay sends no snapshot");
        assert_ne!(f.name, "reset");
        ids.push(seq_of(&f.id.unwrap()));
    }
    assert_eq!(ids, [4, 5, 7]);
    // Live from then on, with no duplicate of the replayed events.
    t2.tap().tool_finished("b", None, "echo__a", None, None, "");
    let f = sse.next().await;
    assert_eq!(seq_of(&f.id.unwrap()), 8);
}

#[tokio::test]
async fn bad_last_event_id_variants() {
    let aw = world().await;
    let t = open_entry(&aw, "t1", aw.w.alice, Uuid::new_v4(), false, false);
    t.tap().tool_started("a", None, "echo__a", None, &json!({}));
    let epoch = aw.hub.epoch().to_string();
    let cases = [
        ("deadbeefdeadbeef-1".to_string(), "epoch"),
        ("garbage".to_string(), "malformed"),
        (format!("{epoch}-notanumber"), "malformed"),
        (format!("{epoch}-"), "malformed"),
    ];
    for (header, reason) in cases {
        let mut sse = Sse::open(&aw, &aw.w.token, "", Some(&header)).await.unwrap();
        let (name, data) = sse.event().await;
        assert_eq!((name.as_str(), data["reason"].as_str()), ("reset", Some(reason)), "{header}");
        let (name, snap) = sse.event().await;
        assert_eq!(name, "snapshot", "{header}");
        assert_eq!(snap["items"].as_array().unwrap().len(), 1);
    }
    // A matching header does not reset.
    let mut sse = Sse::open(&aw, &aw.w.token, "", Some(&format!("{epoch}-0"))).await.unwrap();
    let f = sse.next().await;
    assert_eq!(f.name, "turn.started");
}

#[tokio::test]
async fn future_seq_is_malformed() {
    let aw = world().await;
    let t = open_entry(&aw, "t1", aw.w.alice, Uuid::new_v4(), false, false);
    t.tap().tool_started("a", None, "echo__a", None, &json!({}));
    let header = format!("{}-9999", aw.hub.epoch());
    let mut sse = Sse::open(&aw, &aw.w.token, "", Some(&header)).await.unwrap();
    let (name, data) = sse.event().await;
    assert_eq!((name.as_str(), data["reason"].as_str()), ("reset", Some("malformed")));
    assert_eq!(sse.event().await.0, "snapshot");
}

#[tokio::test]
async fn replay_too_old_resets() {
    let hub = ActivityHub::with_limits(ActivityConfig::default(), 3, 256, 32 * 1024 * 1024);
    let aw = world_with(Some(hub), vec![], |s| s).await;
    let t = open_entry(&aw, "t1", aw.w.alice, Uuid::new_v4(), false, false); // 1
    for i in 0..4 {
        t.tap().tool_started(&format!("c{i}"), None, "echo__a", None, &json!({})); // 2..5, ring of 3 drops 1,2
    }
    // A bob entry that dropped events does not make alice's replay too old.
    let b = open_entry(&aw, "t-bob", aw.bob, Uuid::new_v4(), false, false); // 6
    for i in 0..4 {
        b.tap().tool_started(&format!("c{i}"), None, "echo__a", None, &json!({}));
    }
    let header = format!("{}-1", aw.hub.epoch());
    let mut sse = Sse::open(&aw, &aw.w.token, "", Some(&header)).await.unwrap();
    let (name, data) = sse.event().await;
    assert_eq!((name.as_str(), data["reason"].as_str()), ("reset", Some("expired")));
    assert_eq!(sse.event().await.0, "snapshot");
    t.tap().tool_started("late", None, "echo__a", None, &json!({}));
    assert_eq!(sse.event().await.0, "tool.started");
    // Bob's stream replays from the same point: his entry also dropped events past it.
    let mut bs = Sse::open(&aw, &aw.bob_token, "", Some(&header)).await.unwrap();
    let (name, data) = bs.event().await;
    assert_eq!((name.as_str(), data["reason"].as_str()), ("reset", Some("expired")));
    // After seq 8 bob's entry still has every buffered event past it: a replay works.
    let header = format!("{}-9", aw.hub.epoch());
    let mut bs = Sse::open(&aw, &aw.bob_token, "", Some(&header)).await.unwrap();
    assert_eq!(bs.next().await.name, "tool.started");
}

#[tokio::test]
async fn lagged_receiver_resets_then_snapshots_and_continues() {
    let hub = ActivityHub::with_broadcast_capacity(ActivityConfig::default(), 2);
    let aw = world_with(Some(hub), vec![], |s| s).await;
    let t = open_entry(&aw, "t1", aw.w.alice, Uuid::new_v4(), false, false);
    let mut sse = Sse::open(&aw, &aw.w.token, "", None).await.unwrap();
    assert_eq!(sse.event().await.0, "snapshot");
    // The test runtime is single-threaded: nothing reads the stream while these publish, so the receiver overruns.
    for i in 0..10 {
        t.tap().tool_started(&format!("c{i}"), None, "echo__a", None, &json!({}));
    }
    let (name, data) = sse.event().await;
    assert_eq!((name.as_str(), data["reason"].as_str()), ("reset", Some("lagged")));
    let (name, snap) = sse.event().await;
    assert_eq!(name, "snapshot");
    assert_eq!(snap["items"][0]["open_tools"], 10);
    t.tap().tool_started("after", None, "echo__a", None, &json!({}));
    let f = sse.next().await;
    assert_eq!(f.name, "tool.started", "stale buffered events are not re-sent after the snapshot");
    assert_eq!(f.data["call_id"], "after");
}

#[tokio::test]
async fn dropped_and_evicted_announced_only_for_visible_entries() {
    let hub = ActivityHub::with_limits(ActivityConfig::default(), 3, 2, 32 * 1024 * 1024);
    let aw = world_with(Some(hub), vec![], |s| s).await;
    let conv = Uuid::new_v4();
    let a_old = open_entry(&aw, "a-old", aw.w.alice, conv, false, false);
    let b_old = open_entry(&aw, "b-old", aw.bob, conv, false, false);
    a_old.end(Outcome::Completed);
    b_old.end(Outcome::Completed);
    let mut sse = Sse::open(&aw, &aw.w.token, "", None).await.unwrap();
    assert_eq!(sse.event().await.0, "snapshot");
    // alice's new entry evicts a-old (oldest ended); bob's evicts b-old.
    let a_new = open_entry(&aw, "a-new", aw.w.alice, conv, false, false);
    let b_new = open_entry(&aw, "b-new", aw.bob, conv, false, false);
    // Both overflow their rings of 3.
    for i in 0..4 {
        b_new.tap().tool_started(&format!("b{i}"), None, "echo__a", None, &json!({}));
    }
    for i in 0..4 {
        a_new.tap().tool_started(&format!("a{i}"), None, "echo__a", None, &json!({}));
    }
    a_new.tap().tool_finished("marker", None, "echo__a", None, None, "");
    let mut seen = vec![];
    loop {
        let (name, data) = sse.event().await;
        let turn = data["turn_id"].as_str().unwrap_or("").to_string();
        let done = data["call_id"] == "marker";
        seen.push((name, turn));
        if done {
            break;
        }
    }
    let of = |n: &str| seen.iter().filter(|(k, _)| k == n).cloned().collect::<Vec<_>>();
    assert_eq!(of("turn.evicted"), [("turn.evicted".to_string(), "a-old".to_string())]);
    assert!(!of("dropped").is_empty());
    assert!(of("dropped").iter().all(|(_, t)| t == "a-new"), "{seen:?}");
    assert!(seen.iter().all(|(_, t)| t != "b-new" && t != "b-old"), "{seen:?}");
}

#[tokio::test]
async fn caps_429_too_many_streams() {
    // Per principal.
    let aw = world_with(None, vec![], |s| s.with_activity_stream_caps(10, 1)).await;
    let _s1 = Sse::open(&aw, &aw.w.token, "", None).await.unwrap();
    let (status, v) = Sse::open(&aw, &aw.w.token, "", None).await.err().unwrap();
    assert_eq!((status, v["code"].as_str()), (429, Some("too_many_streams")));
    assert!(Sse::open(&aw, &aw.bob_token, "", None).await.is_ok(), "another principal still opens");
    // Global.
    let aw = world_with(None, vec![], |s| s.with_activity_stream_caps(1, 4)).await;
    let _s1 = Sse::open(&aw, &aw.w.token, "", None).await.unwrap();
    let (status, _) = Sse::open(&aw, &aw.bob_token, "", None).await.err().unwrap();
    assert_eq!(status, 429);
    // Separate from the approvals counters: the four approvals streams alice may hold use no activity permit.
    let aw = world_with(None, vec![], |s| s.with_activity_stream_caps(10, 1)).await;
    let mut approvals = vec![];
    for _ in 0..4 {
        let r = aw
            .w
            .http
            .get(url(&aw, "/v1/approvals/events"))
            .bearer_auth(&aw.w.token)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        approvals.push(r);
    }
    let r = aw
        .w
        .http
        .get(url(&aw, "/v1/approvals/events"))
        .bearer_auth(&aw.w.token)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 429, "the approvals cap is its own");
    assert!(Sse::open(&aw, &aw.w.token, "", None).await.is_ok());
}

#[tokio::test]
async fn revoked_session_ends_with_session_expired_at_keepalive() {
    let aw = world_with(None, vec![], |s| s.with_approval_keepalive(Duration::from_millis(50))).await;
    let mut sse = Sse::open(&aw, &aw.w.token, "", None).await.unwrap();
    assert_eq!(sse.event().await.0, "snapshot");
    let r = aw
        .w
        .http
        .post(url(&aw, "/admin/logout"))
        .bearer_auth(&aw.w.token)
        .send()
        .await
        .unwrap();
    assert!(r.status().is_success(), "{}", r.status());
    let (name, data) = sse.event().await;
    assert_eq!((name.as_str(), data), ("session_expired", json!({})));
    assert!(sse.frame(HANG).await.is_none(), "the stream ends");
}

#[tokio::test]
async fn grant_removed_drops_detail_at_next_keepalive() {
    let aw = world_with(None, vec![], |s| s.with_approval_keepalive(Duration::from_millis(50))).await;
    let t = open_entry(&aw, "t1", aw.w.alice, Uuid::new_v4(), true, false);
    let mut sse = Sse::open(&aw, &aw.admin_token, "", None).await.unwrap();
    assert_eq!(sse.event().await.0, "snapshot");
    t.tap().tool_started("c1", None, "echo__a", Some("why"), &json!({"x": 1}));
    let f = sse.next().await;
    assert_eq!(f.data["rationale"], "why", "detail while the grant holds");
    sqlx::query("DELETE FROM role_binding WHERE subject_id = $1")
        .bind(aw.admin.0.to_string())
        .execute(&aw.w.pool)
        .await
        .unwrap();
    // Two keepalives: the second was sent after the reload that saw the grant gone.
    for _ in 0..2 {
        loop {
            let frame = sse.frame(HANG).await.expect("stream ended");
            if frame.starts_with(':') {
                break;
            }
        }
    }
    t.tap().tool_started("c2", None, "echo__a", Some("secret"), &json!({"x": 2}));
    assert!(
        sse.try_next(Duration::from_millis(400)).await.is_none(),
        "an admin who lost the grant gets nothing of another user's turn"
    );
}

/// The real policy engine, whose grants lookup fails while `fail` is set.
struct FlakyGrants {
    inner: kubeclaw_policy::SqlPolicyEngine,
    fail: Arc<AtomicBool>,
}

#[async_trait::async_trait]
impl kubeclaw_policy::PolicyEngine for FlakyGrants {
    async fn authorize(
        &self,
        req: &kubeclaw_policy::AuthzRequest,
    ) -> anyhow::Result<kubeclaw_policy::Decision> {
        self.inner.authorize(req).await
    }
    async fn effective_grants(&self, p: kubeclaw_store::PrincipalId) -> anyhow::Result<kubeclaw_policy::PermissionSet> {
        if self.fail.load(Ordering::SeqCst) {
            anyhow::bail!("grants unavailable");
        }
        self.inner.effective_grants(p).await
    }
}

#[tokio::test]
async fn failing_grants_lookup_at_keepalive_keeps_the_stream_and_levels() {
    let fail = Arc::new(AtomicBool::new(false));
    let flag = fail.clone();
    let aw = world_with(None, vec![], move |mut s| {
        s.policy = Arc::new(FlakyGrants {
            inner: kubeclaw_policy::SqlPolicyEngine::new(s.pool.clone()),
            fail: flag,
        });
        s.with_approval_keepalive(Duration::from_millis(50))
    })
    .await;
    let t = open_entry(&aw, "t1", aw.w.alice, Uuid::new_v4(), true, false);
    let mut sse = Sse::open(&aw, &aw.admin_token, "", None).await.unwrap();
    assert_eq!(sse.event().await.0, "snapshot");
    fail.store(true, Ordering::SeqCst);
    for _ in 0..3 {
        let frame = sse.frame(HANG).await.expect("the stream must stay open");
        assert!(frame.starts_with(':'), "only keepalives, no session_expired: {frame}");
    }
    t.tap().tool_started("c1", None, "echo__a", Some("why"), &json!({}));
    let f = sse.next().await;
    assert_eq!((f.name.as_str(), f.data["rationale"].as_str()), ("tool.started", Some("why")), "previous reader kept");
    fail.store(false, Ordering::SeqCst);
    t.tap().tool_finished("c1", None, "echo__a", None, None, "");
    assert_eq!(sse.next().await.name, "tool.finished");
}

#[tokio::test]
async fn approval_id_owner_only_on_stream() {
    let aw = world_with(None, vec![batch("c1"), done()], |s| s).await;
    let (run, id, sha) = start(&aw.w, "c1").await;
    let header = format!("{}-0", aw.hub.epoch());
    // Replay: the pending event is already buffered.
    let mut owner = Sse::open(&aw, &aw.w.token, "", Some(&header)).await.unwrap();
    let mut admin = Sse::open(&aw, &aw.admin_token, "", Some(&header)).await.unwrap();
    for (sse, is_owner) in [(&mut owner, true), (&mut admin, false)] {
        let pending = loop {
            let f = sse.next().await;
            if f.name == "approval.pending" {
                break f.data;
            }
        };
        assert_eq!(pending.get("approval_id").is_some(), is_owner, "replay owner={is_owner}");
        if is_owner {
            assert_eq!(pending["approval_id"], id.to_string());
        }
    }
    // Live: the resolution reaches both streams.
    assert_eq!(decide(&aw.w, id, "approve", &sha).await.0, 200);
    for (sse, is_owner) in [(&mut owner, true), (&mut admin, false)] {
        let resolved = loop {
            let f = sse.next().await;
            if f.name == "approval.resolved" {
                break f.data;
            }
        };
        assert_eq!(resolved.get("approval_id").is_some(), is_owner, "live owner={is_owner}");
    }
    finish(&aw.w, run).await;
}

#[tokio::test]
async fn new_member_flag_reload_at_keepalive() {
    let aw = world_with(None, vec![], |s| s.with_approval_keepalive(Duration::from_millis(50))).await;
    let conv = Uuid::new_v4();
    let t = open_entry(&aw, "t1", aw.w.alice, conv, true, true);
    let mut sse = Sse::open(&aw, &aw.bob_token, "", None).await.unwrap();
    let (_, snap) = sse.event().await;
    assert!(snap["items"].as_array().unwrap().is_empty());
    t.tap().tool_started("c1", None, "echo__a", Some("why"), &json!({}));
    assert!(sse.try_next(Duration::from_millis(200)).await.is_none());
    aw.members.set(aw.bob, &[conv]);
    for _ in 0..2 {
        loop {
            let frame = sse.frame(HANG).await.expect("stream ended");
            if frame.starts_with(':') {
                break;
            }
        }
    }
    t.tap().tool_started("c2", None, "echo__a", Some("why"), &json!({}));
    let f = sse.next().await;
    assert_eq!((f.name.as_str(), f.data["call_id"].as_str()), ("tool.started", Some("c2")));
    assert!(f.data.get("rationale").is_none(), "members see status only");
}

#[tokio::test]
async fn stream_permits_released_on_disconnect() {
    let aw = world_with(None, vec![], |s| {
        s.with_activity_stream_caps(10, 1).with_approval_keepalive(Duration::from_millis(50))
    })
    .await;
    let s1 = Sse::open(&aw, &aw.w.token, "", None).await.unwrap();
    assert!(Sse::open(&aw, &aw.w.token, "", None).await.is_err());
    drop(s1);
    tokio::time::timeout(HANG, async {
        loop {
            if Sse::open(&aw, &aw.w.token, "", None).await.is_ok() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("the permit was never released");
}

// ---------------------------------------------------------------------------------------------------------- end to end

fn label(profile: &str) -> RunLabel {
    RunLabel {
        id: Uuid::new_v4(),
        profile: profile.into(),
        mode: "foreground".into(),
    }
}

#[tokio::test]
async fn subagent_foreground_events_tagged_with_run_id() {
    let aw = world().await;
    let t = open_entry(&aw, "t1", aw.w.alice, Uuid::new_v4(), true, false);
    let run = label("researcher");
    let rt = t.tap().for_run(run.clone(), None);
    let scope = rt.run_started(None);
    rt.tool_started("c1", Some(0), "echo__a", None, &json!({}));
    rt.tool_finished("c1", Some(0), "echo__a", None, None, "ok");
    scope.end(
        kubeclaw_store::agent_run::RunStatus::Completed,
        &Default::default(),
    );
    t.tap().tool_started("c2", None, "echo__a", None, &json!({}));
    let (_, v) = get_as(&aw, &aw.w.token, "/v1/activity/turns/t1").await;
    let events = v["events"].as_array().unwrap();
    let tagged: Vec<&str> = events
        .iter()
        .filter(|e| e["run_id"] == run.id.to_string())
        .map(|e| e["kind"].as_str().unwrap())
        .collect();
    assert_eq!(tagged, ["run.started", "tool.started", "tool.finished", "run.ended"]);
    let started = events.iter().find(|e| e["kind"] == "run.started").unwrap();
    assert_eq!(started["run"]["profile"], "researcher");
    let own = events.iter().find(|e| e["call_id"] == "c2").unwrap();
    assert!(own.get("run_id").is_none());
}

#[tokio::test]
async fn background_run_entry_has_parent_turn_id() {
    let aw = world().await;
    let parent = open_entry(&aw, "parent", aw.w.alice, Uuid::new_v4(), false, false);
    let run = RunLabel {
        id: Uuid::new_v4(),
        profile: "bg".into(),
        mode: "background".into(),
    };
    let mut i = info("run-entry", aw.w.alice, Uuid::new_v4(), false, false);
    i.kind = EntryKind::AgentRun;
    i.parent_turn_id = Some("parent".into());
    i.run = Some(run.clone());
    let _entry = aw.hub.open(i);
    let items = turns(&aw, &aw.w.token).await;
    let e = items.iter().find(|i| i["turn_id"] == "run-entry").unwrap();
    assert_eq!(e["kind"], "agent_run");
    assert_eq!(e["parent_turn_id"], "parent");
    assert_eq!(e["run"]["id"], run.id.to_string());
    assert_eq!(e["run"]["mode"], "background");
    let (_, v) = get_as(&aw, &aw.w.token, "/v1/activity/turns/run-entry").await;
    assert_eq!(v["events"][0]["turn"]["parent_turn_id"], "parent");
    drop(parent);
}

#[tokio::test]
async fn guard_refusal_shows_refused_by_guard() {
    let aw = world().await;
    let t = open_entry(&aw, "t1", aw.w.alice, Uuid::new_v4(), false, false);
    t.tap().tool_finished(
        "c1",
        Some(0),
        "echo__a",
        Some(FailureCode::NotPermitted),
        Some(RefusedBy::Guard),
        "",
    );
    let (_, v) = get_as(&aw, &aw.w.token, "/v1/activity/turns/t1").await;
    let f = v["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["kind"] == "tool.finished")
        .unwrap();
    assert_eq!(f["refused_by"], "guard");
    assert_eq!(f["ok"], false);
    assert_eq!(f["code"], "not_permitted");
    assert!(f.get("result_text").is_none(), "status level");
}

// ---------------------------------------------------------------------------------------------------------- SSE reader

struct Frame {
    id: Option<String>,
    name: String,
    data: Value,
}

/// Reads server-sent events off a response body, one frame (the text before a blank line) at a time.
struct Sse {
    resp: reqwest::Response,
    buf: String,
}

impl Sse {
    async fn open(aw: &AW, bearer: &str, query: &str, last_event_id: Option<&str>) -> Result<Sse, (u16, Value)> {
        let mut req = aw
            .w
            .http
            .get(url(aw, &format!("/v1/activity/events?{query}")))
            .bearer_auth(bearer);
        if let Some(id) = last_event_id {
            req = req.header("Last-Event-ID", id);
        }
        let resp = req.send().await.unwrap();
        if resp.status() != 200 {
            let status = resp.status().as_u16();
            return Err((status, resp.json().await.unwrap_or(Value::Null)));
        }
        Ok(Sse {
            resp,
            buf: String::new(),
        })
    }

    /// The next frame, or `None` when the stream ended (or nothing came within `wait`).
    async fn frame(&mut self, wait: Duration) -> Option<String> {
        loop {
            if let Some(at) = self.buf.find("\n\n") {
                let frame = self.buf[..at].to_string();
                self.buf.drain(..at + 2);
                return Some(frame);
            }
            match tokio::time::timeout(wait, self.resp.chunk()).await {
                Ok(Ok(Some(chunk))) => self.buf.push_str(&String::from_utf8_lossy(&chunk)),
                _ => return None,
            }
        }
    }

    /// The next non-comment frame within `wait`.
    async fn try_next(&mut self, wait: Duration) -> Option<Frame> {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            let frame = self.frame(left).await?;
            if frame.starts_with(':') {
                continue;
            }
            let field = |name: &str| frame.lines().find_map(|l| l.strip_prefix(name)).map(|s| s.trim().to_string());
            let data = field("data:").unwrap_or_default();
            return Some(Frame {
                id: field("id:"),
                name: field("event:").unwrap_or_default(),
                data: serde_json::from_str(&data).unwrap(),
            });
        }
    }

    async fn next(&mut self) -> Frame {
        self.try_next(HANG).await.expect("the stream ended")
    }

    async fn event(&mut self) -> (String, Value) {
        let f = self.next().await;
        (f.name, f.data)
    }
}
