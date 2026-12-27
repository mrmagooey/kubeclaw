//! Activity in active mode (HA R10 task 5): the list reads `turn` rows, so every coordinator lists every turn (HA-D14); a turn's detail
//! and its per-turn event stream are served by the coordinator that owns the turn; the unfiltered stream stays local. Replicas here are
//! real admin routers over one database, each with its own activity hub and `Forwarder`.

mod common;

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::response::Response;
use axum::routing::get;
use common::activity_world::{activity_audit, info, tool_pair, Members, Sse};
use common::approvals_world::{seed_password, CHAN, PASSWORD};
use common::delegated_http::{self as dh, Sse as DSse};
use common::forward_world::Counting;
use kubeclaw_coordinator::activity::{ActivityHub, ActivityTurn};
use kubeclaw_coordinator::forward::{Forwarder, PgOwners, FORWARD_HEADER};
use kubeclaw_coordinator::turn::control::TurnControl;
use kubeclaw_store::access_grant::Scope;
use kubeclaw_store::coordinator_instance::{register, NewInstance};
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;
use tokio::net::TcpListener;
use uuid::Uuid;

const WAIT: Duration = Duration::from_secs(10);

struct Rep {
    id: Uuid,
    addr: SocketAddr,
    hub: Arc<ActivityHub>,
    lookups: Arc<Counting>,
}

struct FW {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    http: reqwest::Client,
    members: Arc<Members>,
    alice: PrincipalId,
    bob: PrincipalId,
    carol: PrincipalId,
    alice_t: String,
    bob_t: String,
    carol_t: String,
    root_t: String,
    root: PrincipalId,
    a: Rep,
    b: Rep,
}

async fn register_instance(pool: &PgPool, id: Uuid, port: u16) {
    register(
        pool,
        &NewInstance {
            id,
            pod_name: format!("pod-{id}"),
            pod_ip: "127.0.0.1".into(),
            gateway_port: i32::from(port),
            admin_port: i32::from(port),
            grpc_port: 9004,
            tls: false,
            binary_version: "0.1.0".into(),
            schema_version: 118,
            mode: "active".into(),
        },
    )
    .await
    .unwrap();
}

/// One replica: an admin router with its own hub and a forwarder (`active`), registered with its admin port.
async fn replica(pool: &PgPool, members: &Arc<Members>, active: bool) -> Rep {
    let id = Uuid::new_v4();
    let lookups = Counting::new(Arc::new(PgOwners(pool.clone())));
    let fwd = Forwarder::new(lookups.clone(), id, Duration::from_secs(2));
    let turns = Arc::new(TurnControl::default());
    let hub = turns.activity().clone();
    let src = members.clone();
    let addr = common::spawn_admin_server_tuned(pool.clone(), turns, move |s| {
        let s = s
            .with_member_source(src)
            .with_approval_keepalive(Duration::from_millis(200));
        s.with_forwarder(active.then_some(fwd))
    })
    .await;
    register_instance(pool, id, addr.port()).await;
    Rep {
        id,
        addr,
        hub,
        lookups,
    }
}

async fn world() -> FW {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    common::insert_channel(&pool, CHAN).await;
    let mut ids = Vec::new();
    for name in ["alice", "bob", "carol", "root"] {
        let p = common::insert_user(&pool, name).await;
        seed_password(&pool, p).await;
        ids.push(p);
    }
    common::grant_role(&pool, "user", &ids[3].0.to_string(), "read", "admin:turns").await;
    let members = Arc::new(Members::default());
    let a = replica(&pool, &members, true).await;
    let b = replica(&pool, &members, true).await;
    let mut tokens = Vec::new();
    for name in ["alice", "bob", "carol", "root"] {
        tokens.push(common::http_login(a.addr, name, PASSWORD).await);
    }
    FW {
        pool,
        _g: g,
        http: reqwest::Client::new(),
        members,
        alice: ids[0],
        bob: ids[1],
        carol: ids[2],
        root: ids[3],
        alice_t: tokens[0].clone(),
        bob_t: tokens[1].clone(),
        carol_t: tokens[2].clone(),
        root_t: tokens[3].clone(),
        a,
        b,
    }
}

async fn conversation(pool: &PgPool) -> Uuid {
    let r = format!("ref-{}", Uuid::new_v4());
    kubeclaw_store::conversation::load_or_create_conversation(pool, CHAN, &r)
        .await
        .unwrap()
        .0
}

/// Output settings of the test instance.
async fn set_output(w: &FW, detail: bool, members: bool) {
    sqlx::query("UPDATE channel_instance SET output = $2::jsonb WHERE id = $1")
        .bind(CHAN)
        .bind(json!({"activity_detail": detail, "activity_members": members}))
        .execute(&w.pool)
        .await
        .unwrap();
}

/// A `turn` row; `ended` set means it ended, `conv` `None` leaves the conversation id unset.
async fn row(
    pool: &PgPool,
    owner: Uuid,
    user: PrincipalId,
    conv: Option<Uuid>,
    kind: &str,
    ended: bool,
    minutes_ago: i64,
) -> Uuid {
    let id = Uuid::new_v4();
    let (state, reason, ended_at) = if ended {
        ("ended", Some("completed"), "now()")
    } else {
        ("running", None, "NULL")
    };
    sqlx::query(&format!(
        "INSERT INTO turn (id, kind, channel_instance_id, conversation_ref, principal_id, conversation_id, state, end_reason, ended_at, \
                           owner_instance, lease_until, started_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, {ended_at}, $9, now() + interval '1 minute', now() - make_interval(mins => $10::int))"
    ))
    .bind(id)
    .bind(kind)
    .bind(CHAN)
    .bind(format!("room-{id}"))
    .bind(user.0)
    .bind(conv)
    .bind(state)
    .bind(reason)
    .bind(owner)
    .bind(i32::try_from(minutes_ago).unwrap())
    .execute(pool)
    .await
    .unwrap();
    id
}

/// A turn `rep` runs: its row and its hub entry (detail allowed), owned by alice.
async fn own(w: &FW, rep: &Rep, detail: bool) -> (Uuid, Uuid, ActivityTurn) {
    let conv = conversation(&w.pool).await;
    let id = row(&w.pool, rep.id, w.alice, Some(conv), "inbound", false, 1).await;
    let entry = rep
        .hub
        .open(info(&id.to_string(), w.alice, conv, detail, false));
    (id, conv, entry)
}

fn url(rep: &Rep, path: &str) -> String {
    format!("http://{}{}", rep.addr, path)
}

async fn get_as(http: &reqwest::Client, rep: &Rep, token: &str, path: &str) -> (u16, Value) {
    let r = http
        .get(url(rep, path))
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
}

async fn open_stream(
    http: &reqwest::Client,
    rep: &Rep,
    token: &str,
    query: &str,
    last: Option<&str>,
) -> (reqwest::header::HeaderMap, Sse) {
    let mut req = http
        .get(url(rep, &format!("/v1/activity/events?{query}")))
        .bearer_auth(token);
    if let Some(l) = last {
        req = req.header("Last-Event-ID", l);
    }
    let resp = req.send().await.unwrap();
    assert_eq!(resp.status(), 200);
    (resp.headers().clone(), Sse::from_response(resp))
}

async fn mint_key(w: &FW) -> String {
    let r = w
        .http
        .post(url(&w.a, "/v1/api-keys"))
        .bearer_auth(&w.alice_t)
        .json(&json!({"name": "k", "approvals": false}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);
    r.json::<Value>().await.unwrap()["key"]
        .as_str()
        .unwrap()
        .to_string()
}

fn ids(v: &Value) -> Vec<String> {
    v["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["id"].as_str().unwrap().to_string())
        .collect()
}

// ---------------------------------------------------------------------------------------------------------------- detail

#[tokio::test]
async fn activity_detail_on_b_for_a_turn_owned_by_a_is_served_by_a() {
    let w = world().await;
    let (id, _, entry) = own(&w, &w.a, true).await;
    tool_pair(&entry, "c1", json!({"q": 1}));
    let (status, v) = get_as(
        &w.http,
        &w.b,
        &w.alice_t,
        &format!("/v1/activity/turns/{id}"),
    )
    .await;
    assert_eq!(status, 200, "{v}");
    // The owner's view: A's epoch, at detail, with the buffered events.
    assert_eq!(v["epoch"], w.a.hub.epoch());
    assert_ne!(v["epoch"], w.b.hub.epoch());
    assert_eq!(v["turn"]["level"], "detail");
    assert_eq!(v["turn"]["id"], id.to_string());
    assert!(!v["events"].as_array().unwrap().is_empty());
    assert!(w.b.hub.turn_ids().is_empty(), "B never copies the entry");
    // An admin's first detail read writes one audit row, on A, however many times it is read and through whom.
    for rep in [&w.b, &w.b, &w.a] {
        let (status, v) =
            get_as(&w.http, rep, &w.root_t, &format!("/v1/activity/turns/{id}")).await;
        assert_eq!((status, v["turn"]["level"].as_str()), (200, Some("detail")));
    }
    let rows = activity_audit(&w.pool).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].0, w.root.0);
}

#[tokio::test]
async fn the_forwarded_detail_keeps_visibility_a_stranger_gets_the_same_404_as_for_an_unknown_turn()
{
    let w = world().await;
    let (id, _, _entry) = own(&w, &w.a, true).await;
    let (s1, b1) = get_as(&w.http, &w.b, &w.bob_t, &format!("/v1/activity/turns/{id}")).await;
    let (s2, b2) = get_as(
        &w.http,
        &w.b,
        &w.bob_t,
        &format!("/v1/activity/turns/{}", Uuid::new_v4()),
    )
    .await;
    assert_eq!((s1, s2), (404, 404));
    assert_eq!(b1, b2);
    assert_eq!(b1["code"], "not_found");
}

#[tokio::test]
async fn an_unauthenticated_caller_causes_no_lookup_and_no_connect() {
    let w = world().await;
    // A turn whose owner accepts connections and counts them.
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let accepted = Arc::new(AtomicUsize::new(0));
    let n = accepted.clone();
    let task = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((s, _)) = l.accept().await {
            n.fetch_add(1, Ordering::SeqCst);
            held.push(s);
        }
    });
    let owner = Uuid::new_v4();
    register_instance(&w.pool, owner, port).await;
    let conv = conversation(&w.pool).await;
    let id = row(&w.pool, owner, w.alice, Some(conv), "inbound", false, 1).await;
    for path in [
        format!("/v1/activity/turns/{id}"),
        format!("/v1/activity/events?turn={id}"),
    ] {
        for token in [None, Some("nonsense")] {
            let mut r = w.http.get(url(&w.b, &path));
            if let Some(t) = token {
                r = r.bearer_auth(t);
            }
            assert_eq!(r.send().await.unwrap().status(), 401, "{path}");
        }
    }
    assert_eq!(w.b.lookups.count(), 0);
    assert_eq!(accepted.load(Ordering::SeqCst), 0);
    task.abort();
}

#[tokio::test]
async fn an_api_key_is_refused_before_any_forward() {
    let w = world().await;
    let (id, _, _entry) = own(&w, &w.a, true).await;
    let key = mint_key(&w).await;
    for path in [
        format!("/v1/activity/turns/{id}"),
        format!("/v1/activity/events?turn={id}"),
    ] {
        let (status, v) = get_as(&w.http, &w.b, &key, &path).await;
        assert_eq!(
            (status, v["code"].as_str()),
            (403, Some("session_required")),
            "{path}"
        );
    }
    assert_eq!(w.b.lookups.count(), 0);
}

#[tokio::test]
async fn a_guarded_detail_request_never_forwards() {
    let w = world().await;
    let (id, _, _entry) = own(&w, &w.a, true).await;
    for path in [format!("/v1/activity/turns/{id}")] {
        let r = w
            .http
            .get(url(&w.b, &path))
            .bearer_auth(&w.alice_t)
            .header(FORWARD_HEADER, Uuid::new_v4().to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 404);
    }
    let r = w
        .http
        .get(url(&w.b, &format!("/v1/activity/events?turn={id}")))
        .bearer_auth(&w.alice_t)
        .header(FORWARD_HEADER, Uuid::new_v4().to_string())
        .send()
        .await
        .unwrap();
    // The stream answers locally (an empty snapshot, as for any turn the hub does not hold).
    assert_eq!(r.status(), 200);
    assert_eq!(w.b.lookups.count(), 0);
}

#[tokio::test]
async fn detail_for_a_turn_whose_owner_is_dead_is_404() {
    let w = world().await;
    let (id, _, _entry) = own(&w, &w.a, true).await;
    sqlx::query("UPDATE coordinator_instance SET stopped_at = now() WHERE id = $1")
        .bind(w.a.id)
        .execute(&w.pool)
        .await
        .unwrap();
    let (status, v) = get_as(
        &w.http,
        &w.b,
        &w.alice_t,
        &format!("/v1/activity/turns/{id}"),
    )
    .await;
    assert_eq!((status, v["code"].as_str()), (404, Some("not_found")));
}

#[tokio::test]
async fn a_turn_this_coordinator_owns_but_does_not_hold_is_404() {
    let w = world().await;
    let conv = conversation(&w.pool).await;
    let id = row(&w.pool, w.b.id, w.alice, Some(conv), "inbound", false, 1).await;
    let (status, _) = get_as(
        &w.http,
        &w.b,
        &w.alice_t,
        &format!("/v1/activity/turns/{id}"),
    )
    .await;
    assert_eq!(status, 404);
}

#[tokio::test]
async fn detail_for_an_unreachable_owner_is_503_owner_unavailable() {
    let w = world().await;
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    drop(l);
    let dead = Uuid::new_v4();
    register_instance(&w.pool, dead, port).await;
    let conv = conversation(&w.pool).await;
    let id = row(&w.pool, dead, w.alice, Some(conv), "inbound", false, 1).await;
    let (status, v) = get_as(
        &w.http,
        &w.b,
        &w.alice_t,
        &format!("/v1/activity/turns/{id}"),
    )
    .await;
    assert_eq!(
        (status, v["code"].as_str()),
        (503, Some("owner_unavailable")),
        "{v}"
    );
}

// ---------------------------------------------------------------------------------------------------------------- stream

#[tokio::test]
async fn a_per_turn_event_stream_on_b_follows_the_turn_on_a() {
    let w = world().await;
    let (id, _, entry) = own(&w, &w.a, true).await;
    let (headers, mut sse) =
        open_stream(&w.http, &w.b, &w.alice_t, &format!("turn={id}"), None).await;
    assert!(headers["content-type"]
        .to_str()
        .unwrap()
        .starts_with("text/event-stream"));
    let first = sse.next().await;
    assert_eq!(first.name, "snapshot");
    assert_eq!(first.data["epoch"], w.a.hub.epoch());
    assert_eq!(ids(&first.data), [id.to_string()]);
    tool_pair(&entry, "c1", json!({}));
    let ev = sse.next().await;
    assert_eq!(ev.name, "tool.started");
    let last = ev.id.clone().unwrap();
    assert!(last.starts_with(w.a.hub.epoch()), "{last}");
    assert_eq!(sse.next().await.name, "tool.finished");
    drop(sse);
    // A new event while disconnected; the resume carries A's epoch and replays what was missed, with no snapshot.
    tool_pair(&entry, "c2", json!({}));
    let (_, mut again) = open_stream(
        &w.http,
        &w.b,
        &w.alice_t,
        &format!("turn={id}"),
        Some(&last),
    )
    .await;
    assert_eq!(
        again.next().await.name,
        "tool.finished",
        "the rest of c1 first"
    );
    let next = again.next().await;
    assert_eq!(
        (next.name.as_str(), next.data["call_id"].as_str()),
        ("tool.started", Some("c2"))
    );
}

#[tokio::test]
async fn a_per_turn_stream_ends_when_the_owner_connection_drops_and_the_client_reconnects_to_the_new_owner(
) {
    let w = world().await;
    // The first owner is a stub that sends one frame and closes.
    let app = axum::Router::new().route(
        "/v1/activity/events",
        get(|| async {
            let frame = "id: old-1\nevent: snapshot\ndata: {\"epoch\":\"old\",\"items\":[]}\n\n";
            let body = Body::from_stream(futures::stream::iter([Ok::<_, Infallible>(
                bytes::Bytes::from(frame),
            )]));
            Response::builder()
                .header("content-type", "text/event-stream")
                .header("connection", "close")
                .body(body)
                .unwrap()
        }),
    );
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let server = tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    let stub = Uuid::new_v4();
    register_instance(&w.pool, stub, port).await;
    let conv = conversation(&w.pool).await;
    let id = row(&w.pool, stub, w.alice, Some(conv), "inbound", false, 1).await;
    let (_, mut sse) = open_stream(&w.http, &w.b, &w.alice_t, &format!("turn={id}"), None).await;
    assert_eq!(sse.next().await.name, "snapshot");
    assert!(
        sse.try_next(WAIT).await.is_none(),
        "the stream ends with the owner's connection"
    );
    // The turn moves: the stub is gone and a new owner holds the turn.
    server.abort();
    let _ = server.await;
    sqlx::query("UPDATE coordinator_instance SET stopped_at = now() WHERE id = $1")
        .bind(stub)
        .execute(&w.pool)
        .await
        .unwrap();
    let c = replica(&w.pool, &w.members, true).await;
    let _held = c
        .hub
        .open(info(&id.to_string(), w.alice, conv, true, false));
    sqlx::query("UPDATE turn SET owner_instance = $2 WHERE id = $1")
        .bind(id)
        .bind(c.id)
        .execute(&w.pool)
        .await
        .unwrap();
    // The client reconnects with the old owner's id: B's cached owner refuses, B looks up afresh, and the new owner answers a reset (as for
    // any id of another epoch) and a snapshot.
    let (_, mut again) = open_stream(
        &w.http,
        &w.b,
        &w.alice_t,
        &format!("turn={id}"),
        Some("old-1"),
    )
    .await;
    let reset = again.next().await;
    assert_eq!(
        (reset.name.as_str(), reset.data["reason"].as_str()),
        ("reset", Some("restart"))
    );
    let snap = again.next().await;
    assert_eq!(
        (snap.name.as_str(), snap.data["epoch"].as_str()),
        ("snapshot", Some(c.hub.epoch()))
    );
    assert_eq!(ids(&snap.data), [id.to_string()]);
}

#[tokio::test]
async fn the_unfiltered_stream_on_b_shows_only_local_events() {
    let w = world().await;
    let (a_id, _, a_entry) = own(&w, &w.a, true).await;
    let (b_id, _, b_entry) = own(&w, &w.b, true).await;
    let (_, mut sse) = open_stream(&w.http, &w.b, &w.alice_t, "", None).await;
    let snap = sse.next().await;
    assert_eq!(snap.data["epoch"], w.b.hub.epoch());
    assert_eq!(ids(&snap.data), [b_id.to_string()]);
    // A's events never reach B's stream; B's own do.
    tool_pair(&a_entry, "from-a", json!({}));
    tool_pair(&b_entry, "from-b", json!({}));
    let ev = sse.next().await;
    assert_eq!(
        (ev.name.as_str(), ev.data["call_id"].as_str()),
        ("tool.started", Some("from-b")),
        "{a_id}"
    );
    assert_eq!(
        w.b.lookups.count(),
        0,
        "the unfiltered stream never consults the owner table"
    );
}

// ---------------------------------------------------------------------------------------------------------------- list

#[tokio::test]
async fn the_list_on_b_shows_a_turn_owned_by_a_from_its_row_with_null_counters() {
    let w = world().await;
    let (id, conv, entry) = own(&w, &w.a, true).await;
    tool_pair(&entry, "c1", json!({}));
    let (status, v) = get_as(&w.http, &w.b, &w.alice_t, "/v1/activity/turns").await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(v["epoch"], w.b.hub.epoch());
    let item = &v["items"][0];
    assert_eq!(ids(&v), [id.to_string()]);
    assert_eq!(item["status"], "running");
    assert_eq!(item["kind"], "inbound");
    assert_eq!(item["conversation_id"], conv.to_string());
    assert_eq!(item["channel_instance"], CHAN);
    assert_eq!(item["user"]["username"], "alice");
    assert_eq!(
        item["level"], "status",
        "a row-only entry is never at detail"
    );
    for k in [
        "model",
        "model_calls",
        "input_tokens",
        "output_tokens",
        "context_window_tokens",
        "last_input_tokens",
        "open_tools",
        "pending_approvals",
        "dropped",
    ] {
        assert!(item[k].is_null(), "{k}: {item}");
    }
    // A's own list has the counters.
    let (_, a) = get_as(&w.http, &w.a, &w.alice_t, "/v1/activity/turns").await;
    assert_eq!(a["items"][0]["model"], "m");
    assert!(a["items"][0]["model_calls"].is_number());
}

#[tokio::test]
async fn the_list_prefers_the_hub_entry_over_the_row_for_a_local_turn() {
    let w = world().await;
    let (id, _, _entry) = own(&w, &w.b, true).await;
    let (_, v) = get_as(&w.http, &w.b, &w.alice_t, "/v1/activity/turns").await;
    assert_eq!(ids(&v), [id.to_string()], "no duplicate id");
    assert_eq!(v["items"][0]["model"], "m");
    assert_eq!(v["items"][0]["model_calls"], 0);
    assert_eq!(v["items"][0]["level"], "detail");
}

#[tokio::test]
async fn a_row_only_entry_respects_owner_admin_and_member_visibility() {
    let w = world().await;
    // Detail and member access are on for the instance: a row-only entry still never reaches detail.
    set_output(&w, true, true).await;
    let (id, conv, _entry) = own(&w, &w.a, true).await;
    w.members.set(w.bob, &[conv]);
    for (who, token) in [
        ("alice", &w.alice_t),
        ("root", &w.root_t),
        ("bob", &w.bob_t),
    ] {
        let (_, v) = get_as(&w.http, &w.b, token, "/v1/activity/turns").await;
        assert_eq!(ids(&v), [id.to_string()], "{who}");
        assert_eq!(v["items"][0]["level"], "status", "{who}");
    }
    let (_, v) = get_as(&w.http, &w.b, &w.carol_t, "/v1/activity/turns").await;
    assert!(ids(&v).is_empty(), "a stranger sees nothing");
    // With the instance's switches off, a member and (for detail) nobody else see it; owner and admin still see status.
    set_output(&w, false, false).await;
    let (_, v) = get_as(&w.http, &w.b, &w.bob_t, "/v1/activity/turns").await;
    assert!(
        ids(&v).is_empty(),
        "members_allowed is read from the row's instance"
    );
    let (_, v) = get_as(&w.http, &w.b, &w.alice_t, "/v1/activity/turns").await;
    assert_eq!(v["items"][0]["level"], "status");
    assert!(w.carol != w.bob);
}

#[tokio::test]
async fn the_list_pages_over_the_union_with_one_keyset() {
    let w = world().await;
    let conv = conversation(&w.pool).await;
    let mut want = Vec::new();
    let _local: Vec<_> = (0..2)
        .map(|_| {
            let id = Uuid::new_v4();
            want.push(id.to_string());
            w.b.hub
                .open(info(&id.to_string(), w.alice, conv, false, false))
        })
        .collect();
    for minutes in [5, 10, 15] {
        let id = row(
            &w.pool,
            w.a.id,
            w.alice,
            Some(conv),
            "inbound",
            false,
            minutes,
        )
        .await;
        want.push(id.to_string());
    }
    // An ended row within retention is listed after the live ones.
    want.push(
        row(&w.pool, w.a.id, w.alice, Some(conv), "scheduled", true, 20)
            .await
            .to_string(),
    );
    let (_, all) = get_as(&w.http, &w.b, &w.alice_t, "/v1/activity/turns?limit=100").await;
    let full = ids(&all);
    let mut sorted = full.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(sorted.len(), 6, "{full:?}");
    assert_eq!(
        &full[2..5],
        &want[2..5],
        "the rows follow the hub entries, newest first"
    );
    assert_eq!(full[5], want[5], "ended last");
    let mut paged = Vec::new();
    let mut cursor: Option<String> = None;
    let mut pages = 0;
    loop {
        let q = match &cursor {
            Some(c) => format!("/v1/activity/turns?limit=2&cursor={c}"),
            None => "/v1/activity/turns?limit=2".to_string(),
        };
        let (status, v) = get_as(&w.http, &w.b, &w.alice_t, &q).await;
        assert_eq!(status, 200, "{v}");
        paged.extend(ids(&v));
        pages += 1;
        match v["next_cursor"].as_str() {
            Some(c) => cursor = Some(c.to_string()),
            None => break,
        }
        assert!(pages < 10);
    }
    assert_eq!(paged, full);
    assert_eq!(pages, 3);
}

#[tokio::test]
async fn every_turn_kind_the_hub_lists_is_listed_from_its_row_and_a_row_without_a_conversation_is_not(
) {
    let w = world().await;
    let conv = conversation(&w.pool).await;
    let mut want = Vec::new();
    for (kind, as_kind) in [
        ("inbound", "inbound"),
        ("scheduled", "scheduled"),
        ("task_result", "task_result"),
        ("task_group_result", "task_result"),
    ] {
        let id = row(&w.pool, w.a.id, w.alice, Some(conv), kind, false, 1).await;
        want.push((id.to_string(), as_kind));
    }
    // Admitted, not yet attached to a conversation: the hub has no entry for it either (its key is the conversation), so it is not listed.
    let unattached = row(&w.pool, w.a.id, w.alice, None, "inbound", false, 1).await;
    // A maintenance row is never listed.
    sqlx::query("UPDATE turn SET kind = 'maintenance' WHERE id = $1")
        .bind(unattached)
        .execute(&w.pool)
        .await
        .unwrap();
    let (_, v) = get_as(&w.http, &w.b, &w.alice_t, "/v1/activity/turns?limit=100").await;
    let got: Vec<(String, String)> = v["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| {
            (
                i["id"].as_str().unwrap().into(),
                i["kind"].as_str().unwrap().into(),
            )
        })
        .collect();
    assert_eq!(got.len(), 4, "{got:?}");
    for (id, kind) in want {
        assert!(got.contains(&(id.clone(), kind.to_string())), "{id}");
    }
    assert!(!got.iter().any(|(id, _)| *id == unattached.to_string()));
}

#[tokio::test]
async fn single_mode_activity_list_reads_no_turn_rows() {
    // A coordinator without a forwarder: rows owned by anyone are not read, and the list is the hub's, with every field present.
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let members = Arc::new(Members::default());
    common::insert_channel(&pool, CHAN).await;
    let alice = common::insert_user(&pool, "alice").await;
    seed_password(&pool, alice).await;
    let single = replica(&pool, &members, false).await;
    let other = Uuid::new_v4();
    register_instance(&pool, other, 9).await;
    let http = reqwest::Client::new();
    let token = common::http_login(single.addr, "alice", PASSWORD).await;
    let conv = conversation(&pool).await;
    let foreign = row(&pool, other, alice, Some(conv), "inbound", false, 1).await;
    let local = Uuid::new_v4().to_string();
    let _entry = single.hub.open(info(&local, alice, conv, false, false));
    let (status, v) = get_as(&http, &single, &token, "/v1/activity/turns").await;
    assert_eq!(status, 200);
    assert_eq!(ids(&v), std::slice::from_ref(&local));
    let mut item = v["items"][0].clone();
    item.as_object_mut().unwrap().remove("started_at");
    assert_eq!(
        item,
        json!({
            "id": local, "kind": "inbound", "parent_turn_id": null, "run": null, "channel_instance": CHAN,
            "conversation_id": conv.to_string(), "conversation_ref": "ref", "conversation_kind": "direct",
            "user": {"id": alice.0.to_string(), "username": "alice", "integration": false},
            "model": "m", "status": "running", "outcome": null, "ended_at": null, "model_calls": 0, "input_tokens": 0,
            "output_tokens": 0, "context_window_tokens": 200000, "last_input_tokens": null, "open_tools": 0,
            "pending_approvals": 0, "dropped": 0, "level": "status"
        })
    );
    // Detail of a foreign turn is not forwarded either.
    let (status, _) = get_as(
        &http,
        &single,
        &token,
        &format!("/v1/activity/turns/{foreign}"),
    )
    .await;
    assert_eq!(status, 404);
    assert_eq!(single.lookups.count(), 0);
}

/// Ends `id`'s row `ago_minutes` ago.
async fn end_row(pool: &PgPool, id: Uuid, ago_minutes: i32) {
    sqlx::query(
        "UPDATE turn SET state = 'ended', end_reason = 'completed', ended_at = now() - make_interval(mins => $2) WHERE id = $1",
    )
    .bind(id)
    .bind(ago_minutes)
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn an_ended_turns_detail_on_b_is_served_by_its_owner_within_retention() {
    let w = world().await;
    let (id, _, entry) = own(&w, &w.a, true).await;
    tool_pair(&entry, "c1", json!({}));
    entry.end(kubeclaw_coordinator::activity::event::Outcome::Completed);
    end_row(&w.pool, id, 0).await;
    let path = format!("/v1/activity/turns/{id}");
    let (status, v) = get_as(&w.http, &w.b, &w.alice_t, &path).await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(v["epoch"], w.a.hub.epoch(), "the owner's buffer");
    assert_eq!(v["turn"]["level"], "detail");
    assert!(!v["events"].as_array().unwrap().is_empty());
    // A stranger gets the owner's 404, as for an unknown turn.
    let (status, _) = get_as(&w.http, &w.b, &w.bob_t, &path).await;
    assert_eq!(status, 404);
    // The list still shows it from its row.
    let (_, list) = get_as(&w.http, &w.b, &w.alice_t, "/v1/activity/turns").await;
    assert_eq!(ids(&list), [id.to_string()]);
    assert_eq!(list["items"][0]["status"], "ended");
}

#[tokio::test]
async fn an_ended_turn_past_retention_or_with_a_dead_owner_is_404() {
    let w = world().await;
    // Ended two days ago: past the hub's one-day retention, even though the owner is alive and still holds the entry.
    let (old, _, _e1) = own(&w, &w.a, true).await;
    end_row(&w.pool, old, 2 * 24 * 60).await;
    let (status, v) = get_as(
        &w.http,
        &w.b,
        &w.alice_t,
        &format!("/v1/activity/turns/{old}"),
    )
    .await;
    assert_eq!((status, v["code"].as_str()), (404, Some("not_found")));
    // Ended just now, but its owner stopped.
    let (fresh, _, _e2) = own(&w, &w.a, true).await;
    end_row(&w.pool, fresh, 0).await;
    sqlx::query("UPDATE coordinator_instance SET stopped_at = now() WHERE id = $1")
        .bind(w.a.id)
        .execute(&w.pool)
        .await
        .unwrap();
    let (status, v) = get_as(
        &w.http,
        &w.b,
        &w.alice_t,
        &format!("/v1/activity/turns/{fresh}"),
    )
    .await;
    assert_eq!((status, v["code"].as_str()), (404, Some("not_found")));
}

/// A background run on `rep`: an `agent_run` row it owns whose activity entry id is `entry` (no `turn` row holds that id), and the
/// hub entry itself.
async fn background_run(w: &FW, rep: &Rep, entry: &str, status: &str) -> (Uuid, ActivityTurn) {
    let conv = conversation(&w.pool).await;
    let run = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO agent_run (id, profile, mode, principal, conversation_id, channel_instance_id, conversation_ref, parent_turn_id, \
                                parent_tool_use_id, status, profile_snapshot, effective_tools, task_text, owner_instance, activity_turn_id) \
         VALUES ($1, 'general', 'background', $2, $3, $4, 'r', 't', 'u', $5, '{}', '[]', 'x', $6, $7)",
    )
    .bind(run)
    .bind(w.alice.0)
    .bind(conv)
    .bind(CHAN)
    .bind(status)
    .bind(rep.id)
    .bind(entry)
    .execute(&w.pool)
    .await
    .unwrap();
    (run, rep.hub.open(info(entry, w.alice, conv, true, false)))
}

#[tokio::test]
async fn a_background_runs_detail_and_stream_on_b_are_served_by_the_runs_owner() {
    let w = world().await;
    let entry_id = Uuid::new_v4().to_string();
    let (_, entry) = background_run(&w, &w.a, &entry_id, "running").await;
    tool_pair(&entry, "c1", json!({}));
    let path = format!("/v1/activity/turns/{entry_id}");
    let (status, v) = get_as(&w.http, &w.b, &w.alice_t, &path).await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(v["epoch"], w.a.hub.epoch());
    assert!(w.b.hub.turn_ids().is_empty());
    let (status, _) = get_as(&w.http, &w.b, &w.bob_t, &path).await;
    assert_eq!(status, 404, "a stranger gets the owner's 404");
    let (_, mut sse) =
        open_stream(&w.http, &w.b, &w.alice_t, &format!("turn={entry_id}"), None).await;
    let first = sse.next().await;
    assert_eq!(first.name, "snapshot");
    assert_eq!(first.data["epoch"], w.a.hub.epoch());
    tool_pair(&entry, "c2", json!({}));
    assert_eq!(sse.next().await.name, "tool.started");
    // A finished run's entry is still served by its owner while the owner holds it.
    sqlx::query("UPDATE agent_run SET status = 'completed' WHERE activity_turn_id = $1")
        .bind(&entry_id)
        .execute(&w.pool)
        .await
        .unwrap();
    let (status, v) = get_as(&w.http, &w.b, &w.alice_t, &path).await;
    assert_eq!((status, v["epoch"].as_str()), (200, Some(w.a.hub.epoch())));
    // A forwarded call addressed to another instance is refused before authentication, on the detail and on the stream.
    let stream_path = format!("/v1/activity/events?turn={entry_id}");
    for p in [path.as_str(), stream_path.as_str()] {
        let r = w
            .http
            .get(url(&w.b, p))
            .header("x-kubeclaw-forward-to", w.a.id.to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 421, "{p}");
        assert_eq!(r.json::<Value>().await.unwrap()["code"], "not_owner");
    }
}

#[tokio::test]
async fn a_peer_error_that_is_not_an_envelope_is_wrapped_by_this_coordinators_net() {
    let w = world().await;
    let app = axum::Router::new().route(
        "/v1/activity/turns/:id",
        get(|| async {
            Response::builder()
                .status(502)
                .header("content-type", "text/html")
                .body(Body::from("<html>bad gateway</html>"))
                .unwrap()
        }),
    );
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    let owner = Uuid::new_v4();
    register_instance(&w.pool, owner, port).await;
    let conv = conversation(&w.pool).await;
    let id = row(&w.pool, owner, w.alice, Some(conv), "inbound", false, 1).await;
    let (status, v) = get_as(
        &w.http,
        &w.b,
        &w.alice_t,
        &format!("/v1/activity/turns/{id}"),
    )
    .await;
    assert_eq!(status, 502);
    assert_eq!(v["code"], "bad_gateway", "{v}");
}

// ---------------------------------------------------------------------------------------------------------------- keyset (R11 task 11)

/// `n` rows for `user` in `conv` on `owner`: every third one ended, started_at spread over 40 minutes so many rows tie.
async fn bulk_rows(pool: &PgPool, owner: Uuid, user: PrincipalId, conv: Uuid, n: i32) {
    sqlx::query(
        "INSERT INTO turn (id, kind, channel_instance_id, conversation_ref, principal_id, conversation_id, state, end_reason, ended_at, \
                           owner_instance, lease_until, started_at) \
         SELECT gen_random_uuid(), 'inbound', $1, 'room-' || g, $2, $3, \
                CASE WHEN g % 3 = 0 THEN 'ended' ELSE 'running' END, \
                CASE WHEN g % 3 = 0 THEN 'completed' END, \
                CASE WHEN g % 3 = 0 THEN date_trunc('minute', now()) - make_interval(mins => g % 7) END, \
                $4, now() + interval '1 minute', date_trunc('minute', now()) - make_interval(mins => g % 40) \
         FROM generate_series(1, $5) g",
    )
    .bind(CHAN)
    .bind(user.0)
    .bind(conv)
    .bind(owner)
    .bind(n)
    .execute(pool)
    .await
    .unwrap();
}

/// Every page of `path` at `limit`, followed by cursors.
async fn page_all(w: &FW, token: &str, limit: u32) -> Vec<String> {
    let mut all = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..50 {
        let q = match &cursor {
            Some(c) => format!("/v1/activity/turns?limit={limit}&cursor={c}"),
            None => format!("/v1/activity/turns?limit={limit}"),
        };
        let (status, v) = get_as(&w.http, &w.b, token, &q).await;
        assert_eq!(status, 200, "{v}");
        all.extend(ids(&v));
        match v["next_cursor"].as_str() {
            Some(c) => cursor = Some(c.to_string()),
            None => return all,
        }
    }
    panic!("the list never ended");
}

#[tokio::test]
async fn an_operator_list_pages_past_512_rows_with_no_repeat_and_no_gap() {
    let w = world().await;
    let conv = conversation(&w.pool).await;
    bulk_rows(&w.pool, w.a.id, w.alice, conv, 700).await;
    let local = Uuid::new_v4();
    let _entry =
        w.b.hub
            .open(info(&local.to_string(), w.alice, conv, false, false));
    let paged = page_all(&w, &w.root_t, 100).await;
    let mut unique = paged.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), paged.len(), "no repeat");
    assert_eq!(paged.len(), 701, "no gap past 512 rows");
    // A second walk with another page size yields the same order.
    assert_eq!(page_all(&w, &w.root_t, 37).await, paged);
    // The order is the one the store sorts by: unfinished first, newest first, id descending on a tie.
    let want: Vec<String> = sqlx::query_scalar(
        "SELECT id::text FROM turn WHERE id::text <> $1 \
         ORDER BY (state = 'ended'), COALESCE(ended_at, started_at, created_at) DESC, id DESC",
    )
    .bind(local.to_string())
    .fetch_all(&w.pool)
    .await
    .unwrap();
    let rows: Vec<String> = paged
        .into_iter()
        .filter(|i| *i != local.to_string())
        .collect();
    assert_eq!(rows, want);
}

#[tokio::test]
async fn the_members_branch_respects_activity_members() {
    let w = world().await;
    let conv = conversation(&w.pool).await;
    bulk_rows(&w.pool, w.a.id, w.alice, conv, 600).await;
    w.members.set(w.bob, &[conv]);
    set_output(&w, false, false).await;
    assert!(
        page_all(&w, &w.bob_t, 500).await.is_empty(),
        "a member sees nothing while the instance leaves activity_members off"
    );
    set_output(&w, false, true).await;
    let seen = page_all(&w, &w.bob_t, 500).await;
    let mut unique = seen.clone();
    unique.sort();
    unique.dedup();
    assert_eq!((seen.len(), unique.len()), (600, 600));
    assert!(page_all(&w, &w.carol_t, 500).await.is_empty());
}

#[tokio::test]
async fn a_cursor_from_before_the_change_still_pages() {
    use base64::Engine;
    let w = world().await;
    let conv = conversation(&w.pool).await;
    let mut want = Vec::new();
    for minutes in [3, 6, 9, 12] {
        let id = row(
            &w.pool,
            w.a.id,
            w.alice,
            Some(conv),
            "inbound",
            false,
            minutes,
        )
        .await;
        want.push(id);
    }
    let ended = row(&w.pool, w.a.id, w.alice, Some(conv), "inbound", true, 30).await;
    end_row(&w.pool, ended, 2).await;
    // A cursor as the previous release wrote it: [ended flag, i64::MAX - started_at micros, id] of the last row of page one.
    let (started,): (chrono::DateTime<chrono::Utc>,) =
        sqlx::query_as("SELECT started_at FROM turn WHERE id = $1")
            .bind(want[1])
            .fetch_one(&w.pool)
            .await
            .unwrap();
    let old = serde_json::to_vec(&[
        "0".to_string(),
        format!("{:020}", i64::MAX - started.timestamp_micros()),
        want[1].to_string(),
    ])
    .unwrap();
    let cursor = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(old);
    let (status, v) = get_as(
        &w.http,
        &w.b,
        &w.alice_t,
        &format!("/v1/activity/turns?limit=10&cursor={cursor}"),
    )
    .await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(
        ids(&v),
        [want[2], want[3], ended].map(|i| i.to_string()),
        "the rows after the cursor, ended last"
    );
}

/// The `started_at` and `ended_at` of the entry `id` in `rep`'s hub, truncated to the microseconds a row stores.
fn hub_times(
    w: &FW,
    rep: &Rep,
    id: Uuid,
) -> (
    chrono::DateTime<chrono::Utc>,
    Option<chrono::DateTime<chrono::Utc>>,
) {
    let reader = kubeclaw_coordinator::activity::access::Reader {
        principal: w.root,
        admin: true,
        members: Default::default(),
    };
    let s = rep
        .hub
        .visible_summaries(&reader, None, None)
        .into_iter()
        .find(|s| s.turn_id == id.to_string())
        .unwrap();
    let micros = |t: chrono::DateTime<chrono::Utc>| {
        chrono::DateTime::from_timestamp_micros(t.timestamp_micros()).unwrap()
    };
    (micros(s.started_at), s.ended_at.map(micros))
}

/// Every page of the operator list at `limit`, each fetched from the other replica than the last.
async fn page_alternating(w: &FW, limit: u32) -> Vec<String> {
    let mut all = Vec::new();
    let mut cursor: Option<String> = None;
    for n in 0..60 {
        let rep = if n % 2 == 0 { &w.a } else { &w.b };
        let q = match &cursor {
            Some(c) => format!("/v1/activity/turns?limit={limit}&cursor={c}"),
            None => format!("/v1/activity/turns?limit={limit}"),
        };
        let (status, v) = get_as(&w.http, rep, &w.root_t, &q).await;
        assert_eq!(status, 200, "{v}");
        all.extend(ids(&v));
        match v["next_cursor"].as_str() {
            Some(c) => cursor = Some(c.to_string()),
            None => return all,
        }
    }
    panic!("the list never ended");
}

#[tokio::test]
async fn an_operator_list_paged_alternately_through_both_replicas_has_no_repeat_and_no_gap() {
    let w = world().await;
    let conv = conversation(&w.pool).await;
    // Hub entries on both replicas, every third one ended; each row carries the times its hub reports (the precondition of an exact
    // cross-replica page: see the known limit on `active_entries`).
    let mut held = Vec::new();
    let mut want = Vec::new();
    for n in 0..12 {
        let rep = if n % 2 == 0 { &w.a } else { &w.b };
        let id = row(&w.pool, rep.id, w.alice, Some(conv), "inbound", false, 0).await;
        let entry = rep
            .hub
            .open(info(&id.to_string(), w.alice, conv, false, false));
        want.push(id.to_string());
        if n % 3 == 0 {
            entry.end(kubeclaw_coordinator::activity::Outcome::Completed);
            sqlx::query("UPDATE turn SET state = 'ended', end_reason = 'completed', ended_at = now() WHERE id = $1")
                .bind(id)
                .execute(&w.pool)
                .await
                .unwrap();
        } else {
            held.push(entry);
        }
        let (started, ended) = hub_times(&w, rep, id);
        sqlx::query("UPDATE turn SET started_at = $2, ended_at = $3 WHERE id = $1")
            .bind(id)
            .bind(started)
            .bind(ended)
            .execute(&w.pool)
            .await
            .unwrap();
    }
    let single = page_all(&w, &w.root_t, 500).await;
    assert_eq!(single.len(), 12);
    for limit in [1, 2, 5] {
        let alternating = page_alternating(&w, limit).await;
        assert_eq!(alternating, single, "limit {limit}");
    }
    let mut got = single;
    got.sort();
    want.sort();
    assert_eq!(got, want);
}

/// The documented limit (see `active_entries`): the entry a replica's hub holds is keyed by the hub's clock, the other replica's list
/// keys it by its row. When the two differ and straddle the cursor, a list paged through both replicas skips the entry.
#[tokio::test]
async fn entries_whose_hub_and_row_times_differ_can_be_skipped_across_replicas() {
    let w = world().await;
    let conv = conversation(&w.pool).await;
    let x = row(&w.pool, w.a.id, w.alice, Some(conv), "inbound", false, 10).await;
    let _x_entry =
        w.a.hub
            .open(info(&x.to_string(), w.alice, conv, false, false));
    let p = row(&w.pool, w.b.id, w.alice, Some(conv), "inbound", false, 5).await;
    // On b the row (10 minutes ago) puts x after p; on a the hub (now) puts it before p.
    let (page, next) = page_alternating_from(&w, &w.b, 1, None).await;
    assert_eq!(ids(&page), [p.to_string()]);
    let (page, next) = page_alternating_from(&w, &w.a, 1, next.as_deref()).await;
    assert!(ids(&page).is_empty(), "x is skipped: {page}");
    assert!(next.is_none());
}

async fn page_alternating_from(
    w: &FW,
    rep: &Rep,
    limit: u32,
    cursor: Option<&str>,
) -> (Value, Option<String>) {
    let q = match cursor {
        Some(c) => format!("/v1/activity/turns?limit={limit}&cursor={c}"),
        None => format!("/v1/activity/turns?limit={limit}"),
    };
    let (status, v) = get_as(&w.http, rep, &w.root_t, &q).await;
    assert_eq!(status, 200, "{v}");
    let next = v["next_cursor"].as_str().map(str::to_string);
    (v, next)
}

// ---------------------------------------------------------------------------------------------------------------- delegated (R11 task 12)

/// bob holds an `activity` grant on alice.
async fn grant_bob(w: &FW) -> Uuid {
    dh::grant(&w.pool, "bob", "alice", &[Scope::Activity], "carol").await
}

fn delegated_path(path: &str) -> String {
    format!("/v1/delegated/activity/{path}")
}

#[tokio::test]
async fn the_delegated_list_on_b_shows_a_targets_turn_owned_by_a_from_its_row() {
    let w = world().await;
    grant_bob(&w).await;
    let (id, _, entry) = own(&w, &w.a, true).await;
    tool_pair(&entry, "c1", json!({}));
    let (status, v) = dh::get(w.b.addr, &w.bob_t, &delegated_path("turns")).await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(ids(&v), [id.to_string()]);
    let item = &v["items"][0];
    assert_eq!(item["level"], "status");
    assert_eq!(item["user"]["username"], "alice");
    assert!(item["model_calls"].is_null(), "a row-only entry: {item}");
    assert!(
        item.get("approval_id").is_none() && !item.to_string().contains("approval_id"),
        "{item}"
    );
    // Rows of a user bob has no grant on are not listed, and `?user=` narrows.
    let _other = row(
        &w.pool,
        w.a.id,
        w.carol,
        Some(conversation(&w.pool).await),
        "inbound",
        false,
        1,
    )
    .await;
    let (_, v) = dh::get(w.b.addr, &w.bob_t, &delegated_path("turns")).await;
    assert_eq!(ids(&v), [id.to_string()]);
    let (_, v) = dh::get(
        w.b.addr,
        &w.bob_t,
        &delegated_path("turns?user=alice&limit=1"),
    )
    .await;
    assert_eq!(ids(&v), [id.to_string()]);
}

#[tokio::test]
async fn the_delegated_list_pages_over_hub_and_rows_with_one_keyset() {
    let w = world().await;
    grant_bob(&w).await;
    let conv = conversation(&w.pool).await;
    let mut want = Vec::new();
    for minutes in [1, 2, 3] {
        want.push(
            row(
                &w.pool,
                w.a.id,
                w.alice,
                Some(conv),
                "inbound",
                false,
                minutes,
            )
            .await,
        );
    }
    let local = row(&w.pool, w.b.id, w.alice, Some(conv), "inbound", false, 4).await;
    let _entry =
        w.b.hub
            .open(info(&local.to_string(), w.alice, conv, false, false));
    // The local hub entry is keyed by the hub's clock (now): the newest (see the known limit on `active_entries`).
    want.insert(0, local);
    let mut got = Vec::new();
    let mut cursor = String::new();
    let mut ended = false;
    for _ in 0..50 {
        let path = delegated_path(&format!("turns?limit=2{cursor}"));
        let (status, v) = dh::get(w.b.addr, &w.bob_t, &path).await;
        assert_eq!(status, 200, "{v}");
        got.extend(ids(&v));
        match v["next_cursor"].as_str() {
            Some(c) => cursor = format!("&cursor={c}"),
            None => {
                ended = true;
                break;
            }
        }
    }
    assert!(ended, "the cursor never ended within 50 pages");
    let want: Vec<String> = want.iter().map(Uuid::to_string).collect();
    assert_eq!(got, want, "newest first, no repeat, no gap");
}

#[tokio::test]
async fn a_delegated_per_turn_stream_on_b_follows_the_turn_on_a() {
    let w = world().await;
    grant_bob(&w).await;
    let (id, _, entry) = own(&w, &w.a, true).await;
    let path = delegated_path(&format!("events?turn={id}"));
    let mut sse = DSse::open(w.b.addr, &w.bob_t, &path).await.unwrap();
    let first = sse.next().await;
    assert_eq!(first.name, "snapshot");
    assert_eq!(first.data["epoch"], w.a.hub.epoch());
    assert_eq!(ids(&first.data), [id.to_string()]);
    assert_eq!(first.data["items"][0]["user"]["username"], "alice");
    tool_pair(&entry, "c1", json!({"secret": "ARGS"}));
    let ev = sse.next().await;
    assert_eq!(ev.name, "tool.started");
    assert!(ev.id.unwrap().starts_with(w.a.hub.epoch()));
    assert_eq!(ev.data["user"]["username"], "alice");
    assert!(
        !ev.data.to_string().contains("ARGS"),
        "status level: no arguments"
    );
    assert_eq!(sse.next().await.name, "tool.finished");
}

#[tokio::test]
async fn a_delegate_whose_grant_is_revoked_gets_no_forwarded_frames() {
    let w = world().await;
    let grant = grant_bob(&w).await;
    let (id, _, entry) = own(&w, &w.a, true).await;
    let path = delegated_path(&format!("events?turn={id}"));
    let mut sse = DSse::open(w.b.addr, &w.bob_t, &path).await.unwrap();
    assert_eq!(sse.next().await.name, "snapshot");
    dh::revoke(&w.pool, grant, "carol").await;
    tool_pair(&entry, "c1", json!({}));
    // The owner re-reads the grant before each frame, so the event is dropped. Two keepalive comments relayed after the publish are the
    // barrier: the owner handles its queue in order, so everything it would send for the event comes before them. An empty snapshot
    // (a keepalive reload that saw the owner set change) is fine; a tool frame is not.
    let seen = sse.keepalives_recording(2).await;
    let tools: Vec<&str> = seen
        .iter()
        .map(|f| f.name.as_str())
        .filter(|n| n.starts_with("tool."))
        .collect();
    assert!(tools.is_empty(), "frames after the revocation: {tools:?}");
    assert!(seen.iter().all(|f| ids(&f.data).is_empty()));
    // The stream is still live: a fresh grant is noticed at the owner's next reload and a new event is delivered.
    let again = grant_bob(&w).await;
    loop {
        let f = sse.next().await;
        if f.name == "snapshot" && !ids(&f.data).is_empty() {
            break;
        }
    }
    tool_pair(&entry, "c2", json!({}));
    assert_eq!(sse.next().await.name, "tool.started");
    dh::revoke(&w.pool, again, "carol").await;
    // Without a grant at all, B does not follow the turn on A.
    let before = w.b.lookups.count();
    let mut none = DSse::open(w.b.addr, &w.bob_t, &path).await.unwrap();
    let first = none.next().await;
    assert!(ids(&first.data).is_empty());
    assert_eq!(w.b.lookups.count(), before, "no grant: nothing to follow");
}

#[tokio::test]
async fn the_unfiltered_delegated_stream_stays_local() {
    let w = world().await;
    grant_bob(&w).await;
    let (_id, _, entry) = own(&w, &w.a, true).await;
    let before = w.b.lookups.count();
    let mut sse = DSse::open(w.b.addr, &w.bob_t, &delegated_path("events"))
        .await
        .unwrap();
    let first = sse.next().await;
    assert!(ids(&first.data).is_empty(), "B's hub holds nothing");
    tool_pair(&entry, "c1", json!({}));
    // B's stream serves its own hub only: two keepalives after the publish carry no event of A's.
    let seen = sse.keepalives_recording(2).await;
    assert!(
        seen.is_empty(),
        "A's events do not reach B's unfiltered stream"
    );
    assert_eq!(w.b.lookups.count(), before);
}

#[tokio::test]
async fn a_forwarded_delegated_stream_addressed_to_another_instance_gets_421() {
    let w = world().await;
    grant_bob(&w).await;
    let before = w.b.lookups.count();
    let r = w
        .http
        .get(url(&w.b, &delegated_path("events?turn=x")))
        .header("x-kubeclaw-forward-to", w.a.id.to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 421);
    assert_eq!(r.json::<Value>().await.unwrap()["code"], "not_owner");
    // The call that names this instance is served.
    let r = w
        .http
        .get(url(&w.b, &delegated_path("events?turn=x")))
        .bearer_auth(&w.bob_t)
        .header("x-kubeclaw-forward-to", w.b.id.to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(w.b.lookups.count(), before);
}

#[tokio::test]
async fn single_mode_delegated_list_reads_no_rows() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let members = Arc::new(Members::default());
    common::insert_channel(&pool, CHAN).await;
    for name in ["alice", "bob", "carol"] {
        let p = common::insert_user(&pool, name).await;
        seed_password(&pool, p).await;
    }
    let single = replica(&pool, &members, false).await;
    let other = Uuid::new_v4();
    register_instance(&pool, other, 9).await;
    dh::grant(&pool, "bob", "alice", &[Scope::Activity], "carol").await;
    let alice = PrincipalId(dh::uid(&pool, "alice").await);
    let conv = conversation(&pool).await;
    let _foreign = row(&pool, other, alice, Some(conv), "inbound", false, 1).await;
    let local = Uuid::new_v4().to_string();
    let _entry = single.hub.open(info(&local, alice, conv, false, false));
    let token = common::http_login(single.addr, "bob", PASSWORD).await;
    let (status, v) = dh::get(single.addr, &token, &delegated_path("turns")).await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(ids(&v), std::slice::from_ref(&local));
    assert_eq!(v["items"][0]["model_calls"], 0, "the hub's entry");
    assert_eq!(single.lookups.count(), 0);
}

#[tokio::test]
async fn a_delegate_following_another_users_turn_gets_the_unknown_turn_answer_with_no_forward() {
    let w = world().await;
    grant_bob(&w).await;
    // A turn of carol's (no grant) live on A, and one that does not exist.
    let conv = conversation(&w.pool).await;
    let carols = row(&w.pool, w.a.id, w.carol, Some(conv), "inbound", false, 1).await;
    let _entry =
        w.a.hub
            .open(info(&carols.to_string(), w.carol, conv, true, false));
    let before = w.b.lookups.count();
    let mut answers = Vec::new();
    for turn in [carols.to_string(), Uuid::new_v4().to_string()] {
        let path = delegated_path(&format!("events?turn={turn}"));
        let mut sse = DSse::open(w.b.addr, &w.bob_t, &path).await.unwrap();
        let first = sse.next().await;
        answers.push((first.name, first.data["epoch"].clone(), ids(&first.data)));
    }
    assert_eq!(
        answers[0], answers[1],
        "the same answer as for an unknown turn"
    );
    assert_eq!(answers[0].1, w.b.hub.epoch(), "B's own empty snapshot");
    assert_eq!(w.b.lookups.count(), before, "no forward, no owner lookup");
}
