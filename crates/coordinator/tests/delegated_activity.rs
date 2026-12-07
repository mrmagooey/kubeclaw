//! Delegated access, cycle 2 (docs/specs/2026-12-05-v2-delegated-access.md D4-D6, D13): `GET /v1/delegated/activity` and
//! `GET /v1/delegated/activity/events`, always at the status level, never with `approval_id`. alice owns the entries, bob is the delegate,
//! carol another user, dave has no grant, and `root` (`aw.admin`) holds Read on `admin:turns`.

mod common;

use std::time::Duration;

use common::activity_world::*;
use common::approvals_world::{batch, decide, finish, start, PASSWORD};
use common::delegated_http::{self as dh, Sse};
use common::{done, insert_user};
use kubeclaw_store::access_grant::{self, Scope};
use serde_json::{json, Value};
use uuid::Uuid;

const ARGS_MARKER: &str = "TOOL-ARGS-MARKER-2210";

struct D {
    aw: AW,
    carol: String,
    dave: String,
}

async fn add(aw: &AW, name: &str) -> String {
    let p = insert_user(&aw.w.pool, name).await;
    common::approvals_world::seed_password(&aw.w.pool, p).await;
    common::http_login(aw.w.addr, name, PASSWORD).await
}

async fn world_with(
    script: Vec<Vec<kubeclaw_coordinator::llm::StreamEvent>>,
    keepalive: Option<Duration>,
) -> D {
    let aw = common::activity_world::world_with(None, script, move |s| match keepalive {
        Some(k) => s.with_approval_keepalive(k),
        None => s,
    })
    .await;
    let (carol, dave) = (add(&aw, "carol").await, add(&aw, "dave").await);
    D { aw, carol, dave }
}

async fn world() -> D {
    world_with(vec![], None).await
}

impl D {
    async fn grant(&self, delegate: &str, target: &str, scopes: &[Scope]) -> Uuid {
        dh::grant(&self.aw.w.pool, delegate, target, scopes, "carol").await
    }

    async fn get(&self, token: &str, path: &str) -> (u16, Value) {
        dh::get(self.aw.w.addr, token, path).await
    }

    async fn open(&self, token: &str, path: &str) -> Sse {
        Sse::open(self.aw.w.addr, token, path).await.unwrap()
    }
}

fn items(v: &Value) -> Vec<Value> {
    v["items"].as_array().unwrap().clone()
}

#[tokio::test]
async fn a_delegate_sees_the_targets_entries_at_status_only_with_the_label() {
    let d = world().await;
    d.grant("bob", "alice", &[Scope::Activity]).await;
    let t = open_entry(&d.aw, "t1", d.aw.w.alice, Uuid::new_v4(), true, false);
    tool_pair(&t, "c1", json!({"x": ARGS_MARKER}));

    let (status, v) = d.get(&d.aw.bob_token, "/v1/delegated/activity/turns").await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(v["epoch"], d.aw.hub.epoch());
    let got = items(&v);
    assert_eq!(got.len(), 1);
    assert_eq!(
        (got[0]["id"].as_str(), got[0]["level"].as_str()),
        (Some("t1"), Some("status"))
    );
    assert_eq!(got[0]["user"]["username"], "alice");
    assert!(got[0]["user"]["id"].is_string() && got[0]["user"]["integration"] == false);
    // The owner sees the same entry at detail on her own route: the delegated level is the delegate's, not the instance's.
    let (_, own) = d.get(&d.aw.w.token, "/v1/activity/turns").await;
    assert_eq!(items(&own)[0]["level"], "detail");
    // `?user=` narrows.
    let (_, one) = d
        .get(&d.aw.bob_token, "/v1/delegated/activity/turns?user=alice")
        .await;
    assert_eq!(items(&one).len(), 1);
    let (status, bad) = d
        .get(&d.aw.bob_token, "/v1/delegated/activity/turns?user=carol")
        .await;
    assert_eq!(
        (status, bad["code"].as_str(), bad["field"].as_str()),
        (404, Some("not_found"), Some("user"))
    );
    // Bob's own route shows none of alice's.
    assert!(items(&d.get(&d.aw.bob_token, "/v1/activity/turns").await.1).is_empty());
}

#[tokio::test]
async fn an_operator_who_is_also_a_delegate_still_reads_at_status() {
    let d = world().await;
    d.grant("root", "alice", &[Scope::Activity]).await;
    let _t = open_entry(&d.aw, "t1", d.aw.w.alice, Uuid::new_v4(), true, false);
    let (_, op) = d.get(&d.aw.admin_token, "/v1/activity/turns").await;
    assert_eq!(items(&op)[0]["level"], "detail", "as an operator");
    let (_, dg) = d
        .get(&d.aw.admin_token, "/v1/delegated/activity/turns")
        .await;
    assert_eq!(items(&dg)[0]["level"], "status", "as a delegate");
    // Without the grant the operator right does not leak into the delegated route.
    let (_, none) = d
        .get(
            &d.aw.admin_token.clone(),
            "/v1/delegated/activity/turns?user=bob",
        )
        .await;
    assert_eq!(none["code"], "not_found");
}

#[tokio::test]
async fn without_an_active_covering_grant_nothing_is_visible() {
    let d = world().await;
    let _t = open_entry(&d.aw, "t1", d.aw.w.alice, Uuid::new_v4(), true, false);
    d.grant("bob", "alice", &[Scope::ApprovalsRead, Scope::RunsRead])
        .await; // wrong scope
    dh::grant(&d.aw.w.pool, "carol", "bob", &[Scope::Activity], "root").await; // another target
    for (who, token) in [
        ("wrong scope", &d.aw.bob_token),
        ("other target", &d.carol),
        ("no grant", &d.dave),
    ] {
        let (status, v) = d.get(token, "/v1/delegated/activity/turns").await;
        assert_eq!((status, items(&v).len()), (200, 0), "{who}");
        let (status, v) = d
            .get(token, "/v1/delegated/activity/turns?user=alice")
            .await;
        assert_eq!(
            (status, v["code"].as_str()),
            (404, Some("not_found")),
            "{who}"
        );
    }
    // The twin: the covering scope shows the entry.
    d.grant("dave", "alice", &[Scope::Activity]).await;
    assert_eq!(
        items(&d.get(&d.dave, "/v1/delegated/activity/turns").await.1).len(),
        1
    );
}

#[tokio::test]
async fn expired_revoked_and_integration_delegates_see_nothing() {
    let d = world().await;
    let _t = open_entry(&d.aw, "t1", d.aw.w.alice, Uuid::new_v4(), false, false);
    let seen = |d: &D| {
        let token = d.aw.bob_token.clone();
        let addr = d.aw.w.addr;
        async move { dh::get(addr, &token, "/v1/delegated/activity/turns").await }
    };
    let g = d.grant("bob", "alice", &[Scope::Activity]).await;
    assert_eq!(items(&seen(&d).await.1).len(), 1);
    dh::expire(&d.aw.w.pool, g).await;
    assert!(items(&seen(&d).await.1).is_empty(), "expired");
    let g = d.grant("bob", "alice", &[Scope::Activity]).await;
    assert_eq!(items(&seen(&d).await.1).len(), 1);
    dh::revoke(&d.aw.w.pool, g, "carol").await;
    assert!(items(&seen(&d).await.1).is_empty(), "revoked");
    d.grant("bob", "alice", &[Scope::Activity]).await;
    assert!(
        access_grant::set_integration(&d.aw.w.pool, d.aw.bob.0, true)
            .await
            .unwrap()
    );
    assert!(
        items(&seen(&d).await.1).is_empty(),
        "delegate flagged integration"
    );
}

#[tokio::test]
async fn an_api_key_is_session_required_and_a_disabled_hub_is_404() {
    let d = world().await;
    d.grant("bob", "alice", &[Scope::Activity]).await;
    let key = dh::api_key(d.aw.w.addr, &d.aw.bob_token, "bob").await;
    let (status, v) = d.get(&key, "/v1/delegated/activity/turns").await;
    assert_eq!(
        (status, v["code"].as_str()),
        (403, Some("session_required"))
    );
    let refused = Sse::open(d.aw.w.addr, &key, "/v1/delegated/activity/events")
        .await
        .err()
        .unwrap();
    assert_eq!(
        (refused.0, refused.1["code"].as_str()),
        (403, Some("session_required"))
    );
    assert_eq!(
        d.get(&d.aw.bob_token, "/v1/delegated/activity/turns")
            .await
            .0,
        200
    );

    let hub = kubeclaw_coordinator::activity::ActivityHub::new(
        kubeclaw_coordinator::activity::ActivityConfig {
            enabled: false,
            ..Default::default()
        },
    );
    let off = common::activity_world::world_with(Some(hub), vec![], |s| s).await;
    dh::grant(&off.w.pool, "bob", "alice", &[Scope::Activity], "root").await;
    let (status, v) = dh::get(off.w.addr, &off.bob_token, "/v1/delegated/activity/turns").await;
    assert_eq!(
        (status, v["code"].as_str()),
        (404, Some("activity_disabled"))
    );
}

#[tokio::test]
async fn a_delegates_own_entries_are_not_a_delegated_view() {
    let d = world().await;
    d.grant("bob", "alice", &[Scope::Activity]).await;
    let _mine = open_entry(&d.aw, "bobs", d.aw.bob, Uuid::new_v4(), true, false);
    let _hers = open_entry(&d.aw, "alices", d.aw.w.alice, Uuid::new_v4(), true, false);
    let (_, v) = d.get(&d.aw.bob_token, "/v1/delegated/activity/turns").await;
    assert_eq!(
        items(&v)
            .iter()
            .map(|i| i["id"].as_str().unwrap().to_string())
            .collect::<Vec<_>>(),
        ["alices"]
    );
    assert_eq!(
        items(&d.get(&d.aw.bob_token, "/v1/activity/turns").await.1).len(),
        1,
        "his own route still shows his own entry"
    );
}

impl D {
    async fn principal(&self, name: &str) -> kubeclaw_store::PrincipalId {
        kubeclaw_store::PrincipalId(dh::uid(&self.aw.w.pool, name).await)
    }
}

/// A tool start on `turn`: the one frame a stream shows (or filters) for it.
fn ping(turn: &kubeclaw_coordinator::activity::ActivityTurn, call: &str) {
    turn.tap()
        .tool_started(call, None, "echo__a", None, &json!({}));
}

/// `filtered` pinged first, then the visible sentinel: the sentinel must be the NEXT frame.
async fn assert_sentinel_next(
    sse: &mut Sse,
    filtered: &kubeclaw_coordinator::activity::ActivityTurn,
    sentinel: &kubeclaw_coordinator::activity::ActivityTurn,
    why: &str,
) {
    ping(filtered, "filtered");
    ping(sentinel, "sentinel");
    let f = sse.next().await;
    assert_eq!(
        (f.name.as_str(), f.data["call_id"].as_str()),
        ("tool.started", Some("sentinel")),
        "{why}: the filtered frame must not arrive before the sentinel"
    );
    assert_eq!(f.data["user"]["username"], "carol", "{why}");
}

/// alice's entry (the one to filter) and carol's (the sentinel), opened before any stream.
async fn two_entries(
    d: &D,
) -> (
    kubeclaw_coordinator::activity::ActivityTurn,
    kubeclaw_coordinator::activity::ActivityTurn,
) {
    let alice = open_entry(&d.aw, "ta", d.aw.w.alice, Uuid::new_v4(), true, false);
    let carol = open_entry(
        &d.aw,
        "tc",
        d.principal("carol").await,
        Uuid::new_v4(),
        true,
        false,
    );
    (alice, carol)
}

async fn open_events(d: &D) -> Sse {
    let mut sse = d
        .open(&d.aw.bob_token, "/v1/delegated/activity/events")
        .await;
    assert_eq!(sse.next().await.name, "snapshot");
    sse
}

#[tokio::test]
async fn the_stream_delivers_status_frames_with_the_label_and_stops_after_a_revoke() {
    let d = world().await;
    let g = d.grant("bob", "alice", &[Scope::Activity]).await;
    dh::grant(&d.aw.w.pool, "bob", "carol", &[Scope::Activity], "root").await;
    let carol = open_entry(
        &d.aw,
        "tc",
        d.principal("carol").await,
        Uuid::new_v4(),
        true,
        false,
    );
    let mut sse = d
        .open(&d.aw.bob_token, "/v1/delegated/activity/events")
        .await;
    let snap = sse.next().await;
    assert_eq!(
        (snap.name.as_str(), items(&snap.data).len()),
        ("snapshot", 1)
    );

    let t = open_entry(&d.aw, "t1", d.aw.w.alice, Uuid::new_v4(), true, false);
    let f = sse.next().await;
    assert_eq!(f.name, "turn.started");
    assert_eq!(
        (
            f.data["user"]["username"].as_str(),
            f.data["turn"]["level"].as_str()
        ),
        (Some("alice"), Some("status"))
    );
    t.tap().tool_started(
        "c1",
        None,
        "echo__a",
        Some("because"),
        &json!({"x": ARGS_MARKER}),
    );
    let f = sse.next().await;
    assert_eq!(
        (
            f.name.as_str(),
            f.data["call_id"].as_str(),
            f.data["user"]["username"].as_str()
        ),
        ("tool.started", Some("c1"), Some("alice"))
    );
    assert!(
        !f.data.to_string().contains(ARGS_MARKER) && f.data.get("rationale").is_none(),
        "status level: no detail fields"
    );

    dh::revoke(&d.aw.w.pool, g, "carol").await;
    assert_sentinel_next(&mut sse, &t, &carol, "revoked").await;
}

#[tokio::test]
async fn the_stream_drops_a_wrong_scope_and_an_other_target_grant() {
    let d = world().await;
    dh::grant(&d.aw.w.pool, "bob", "carol", &[Scope::Activity], "root").await;
    let (alice, carol) = two_entries(&d).await;
    let mut sse = open_events(&d).await;
    assert_sentinel_next(&mut sse, &alice, &carol, "other target").await;
    d.grant("bob", "alice", &[Scope::ApprovalsRead, Scope::RunsRead])
        .await;
    let mut sse = open_events(&d).await;
    assert_sentinel_next(&mut sse, &alice, &carol, "wrong scope").await;
}

#[tokio::test]
async fn the_stream_drops_an_expired_grant_and_a_delegate_flagged_integration() {
    let d = world().await;
    dh::grant(&d.aw.w.pool, "bob", "carol", &[Scope::Activity], "root").await;
    let g = d.grant("bob", "alice", &[Scope::Activity]).await;
    let (alice, carol) = two_entries(&d).await;
    let mut sse = open_events(&d).await;
    ping(&alice, "twin");
    assert_eq!(
        sse.next().await.data["call_id"],
        "twin",
        "the twin: the grant delivers"
    );
    dh::expire(&d.aw.w.pool, g).await;
    assert_sentinel_next(&mut sse, &alice, &carol, "expired").await;

    // An integration delegate has no active grant at all. The stream runs with a short keepalive and is synchronised on it, never on
    // the clock: a keepalive reloads the visible owners, and once a SECOND keepalive has been seen, every event published before the
    // first one has been consumed (an event still queued is the only ready branch of the stream's loop after the first keepalive).
    let d = world_with(vec![], Some(Duration::from_millis(150))).await;
    dh::grant(&d.aw.w.pool, "bob", "carol", &[Scope::Activity], "root").await;
    d.grant("bob", "alice", &[Scope::Activity]).await;
    let (alice, carol) = two_entries(&d).await;
    let mut sse = open_events(&d).await;
    assert!(
        access_grant::set_integration(&d.aw.w.pool, d.aw.bob.0, true)
            .await
            .unwrap()
    );
    sse.keepalives(2).await;
    ping(&alice, "filtered");
    sse.keepalives(2).await;
    assert!(
        access_grant::set_integration(&d.aw.w.pool, d.aw.bob.0, false)
            .await
            .unwrap()
    );
    sse.keepalives(2).await;
    ping(&carol, "sentinel");
    let f = loop {
        let f = sse.next().await;
        // The reload that restores the grants may send a snapshot first; an event frame must be the sentinel.
        if f.name != "snapshot" {
            break f;
        }
    };
    assert_eq!(f.data["call_id"], "sentinel", "integration delegate");
}

#[tokio::test]
async fn a_grant_created_while_the_stream_is_open_delivers_after_the_next_keepalive() {
    let d = world_with(vec![], Some(Duration::from_millis(150))).await;
    dh::grant(&d.aw.w.pool, "bob", "carol", &[Scope::Activity], "root").await;
    let (alice, _carol) = two_entries(&d).await;
    let mut sse = open_events(&d).await;
    d.grant("bob", "alice", &[Scope::Activity]).await;
    // The next keepalive reloads the visible owners and, as they changed, sends a snapshot that now lists alice's entry.
    let snap = sse.next().await;
    assert_eq!(snap.name, "snapshot");
    let turns: Vec<_> = items(&snap.data)
        .iter()
        .map(|i| i["id"].as_str().unwrap().to_string())
        .collect();
    assert!(turns.contains(&"ta".to_string()), "{turns:?}");
    ping(&alice, "live");
    let f = sse.next().await;
    assert_eq!(
        (
            f.data["call_id"].as_str(),
            f.data["user"]["username"].as_str()
        ),
        (Some("live"), Some("alice"))
    );
}

#[tokio::test]
async fn after_a_broadcast_lag_the_snapshot_is_rebuilt_from_the_grants_as_they_are() {
    let d = world().await;
    let g = d.grant("bob", "alice", &[Scope::Activity]).await;
    let _alice = open_entry(&d.aw, "ta", d.aw.w.alice, Uuid::new_v4(), true, false);
    let mut sse = d
        .open(&d.aw.bob_token, "/v1/delegated/activity/events")
        .await;
    let snap = sse.next().await;
    assert_eq!(
        items(&snap.data).len(),
        1,
        "the twin: alice's entry is visible"
    );
    dh::revoke(&d.aw.w.pool, g, "carol").await;
    // Publish more events than the broadcast holds without yielding to the stream task (the server shares this test's
    // single-threaded runtime), so its receiver lags.
    let carol = d.principal("carol").await;
    let floods: Vec<_> = (0..4)
        .map(|i| open_entry(&d.aw, &format!("f{i}"), carol, Uuid::new_v4(), false, false))
        .collect();
    for turn in &floods {
        for n in 0..400 {
            ping(turn, &format!("c{n}"));
        }
    }
    let reset = sse.next().await;
    assert_eq!(
        (reset.name.as_str(), reset.data["reason"].as_str()),
        ("reset", Some("lagged"))
    );
    let snap = sse.next().await;
    assert_eq!(snap.name, "snapshot");
    assert!(
        items(&snap.data).is_empty(),
        "the revoked owner's entry must not be in the resync snapshot: {}",
        snap.data
    );
}

#[tokio::test]
async fn the_stream_never_projects_the_approval_id_and_a_dead_session_closes_it() {
    let d = world_with(vec![batch("c1"), done()], Some(Duration::from_millis(150))).await;
    d.grant("bob", "alice", &[Scope::Activity]).await;
    let (run, id, sha) = start(&d.aw.w, "c1").await;
    let header = format!("{}-0", d.aw.hub.epoch());
    let mut sse = Sse::open_from(
        d.aw.w.addr,
        &d.aw.bob_token,
        "/v1/delegated/activity/events",
        Some(&header),
    )
    .await
    .unwrap();
    let pending = loop {
        let f = sse.next().await;
        if f.name == "approval.created" {
            break f.data;
        }
    };
    assert!(pending.get("approval_id").is_none(), "{pending}");
    assert!(
        pending["approval"].get("id").is_none() && pending["approval"]["tool"].is_string(),
        "{pending}"
    );
    assert_eq!(pending["user"]["username"], "alice");
    assert_eq!(decide(&d.aw.w, id, "deny", &sha).await.0, 200);
    let resolved = loop {
        let f = sse.next().await;
        if f.name == "approval.resolved" {
            break f.data;
        }
    };
    assert!(
        resolved.get("approval_id").is_none() && resolved["approval"].get("id").is_none(),
        "{resolved}"
    );
    assert_eq!(resolved["approval"]["status"], "denied");
    finish(&d.aw.w, run).await;
    // A snapshot-started stream lists the entry at status too; then the session ends.
    let mut second = d
        .open(&d.aw.bob_token, "/v1/delegated/activity/events")
        .await;
    let snap = second.next().await;
    assert_eq!(
        (
            items(&snap.data).len(),
            items(&snap.data)[0]["level"].as_str()
        ),
        (1, Some("status"))
    );
    let r = reqwest::Client::new()
        .delete(format!("http://{}/v1/session", d.aw.w.addr))
        .bearer_auth(&d.aw.bob_token)
        .send()
        .await
        .unwrap();
    assert!(r.status().is_success());
    assert!(second.closed_within(Duration::from_secs(5)).await);
}

#[tokio::test]
async fn the_list_pages_by_keyset_keeps_its_epoch_and_refuses_unknown_and_out_of_range_input() {
    let d = world().await;
    d.grant("bob", "alice", &[Scope::Activity]).await;
    let mut turns: Vec<_> = ["t1", "t2", "t3"]
        .iter()
        .map(|t| open_entry(&d.aw, t, d.aw.w.alice, Uuid::new_v4(), true, false))
        .collect();
    turns
        .remove(2)
        .end(kubeclaw_coordinator::activity::Outcome::Completed);
    let (status, all) = d.get(&d.aw.bob_token, "/v1/delegated/activity/turns").await;
    assert_eq!(status, 200, "{all}");
    assert!(
        all["epoch"].is_string() && all["next_cursor"].is_null(),
        "{all}"
    );
    let order: Vec<String> = items(&all)
        .iter()
        .map(|i| i["id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(order.len(), 3);
    assert_eq!(
        order.last().map(String::as_str),
        Some("t3"),
        "live entries first, the ended one last"
    );
    let (mut seen, mut cursor) = (Vec::new(), None::<String>);
    loop {
        let path = match &cursor {
            Some(c) => format!("/v1/delegated/activity/turns?limit=1&cursor={c}"),
            None => "/v1/delegated/activity/turns?limit=1".to_string(),
        };
        let (status, page) = d.get(&d.aw.bob_token, &path).await;
        assert_eq!(status, 200, "{page}");
        seen.extend(
            items(&page)
                .iter()
                .map(|i| i["id"].as_str().unwrap().to_string()),
        );
        match page["next_cursor"].as_str() {
            Some(c) => cursor = Some(c.to_string()),
            None => break,
        }
    }
    assert_eq!(
        seen, order,
        "a limit-1 walk reaches every entry once, in the list order"
    );
    for (q, code, field) in [
        ("limit=0", "invalid_limit", "limit"),
        ("limit=501", "invalid_limit", "limit"),
        ("cursor=nope", "invalid_cursor", "cursor"),
        ("conversation=x", "invalid_conversation", "conversation"),
        ("wait=1", "unknown_parameter", "wait"),
    ] {
        let (status, v) = d
            .get(
                &d.aw.bob_token,
                &format!("/v1/delegated/activity/turns?{q}"),
            )
            .await;
        assert_eq!(
            (status, v["code"].as_str(), v["field"].as_str()),
            (400, Some(code), Some(field)),
            "{q}"
        );
    }
    // The old path is gone: the list lives under `/turns`, as the owner's does.
    assert_eq!(
        d.get(&d.aw.bob_token, "/v1/delegated/activity").await.0,
        404
    );
    let (status, v) = d
        .get(&d.aw.bob_token, "/v1/delegated/activity/events?bogus=1")
        .await;
    assert_eq!(
        (status, v["code"].as_str()),
        (400, Some("unknown_parameter"))
    );
}
