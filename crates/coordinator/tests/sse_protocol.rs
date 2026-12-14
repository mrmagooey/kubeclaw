//! Cycle E (docs/specs/2026-12-06-v2-api-consistency.md convention 10, finding C-19): ONE protocol suite run against all six streams: the
//! owner and delegated approval streams, the owner and delegated activity streams, and the agent-run and tool-call event streams. Each
//! test is one rule of the protocol (`admin::sse`); a stream-specific `emit` produces one data event of that stream.
//!
//! The server shares the tests' single-threaded runtime, so a test that emits without awaiting makes the stream's receiver lag. The sentinel
//! technique is used throughout: after the frames of interest a last event is emitted and must be the very next frame.

mod common;

use std::time::Duration;

use common::activity_world::{open_entry, world_with, AW};
use common::approvals_world::{seed_password, PASSWORD};
use common::delegated_http::{self as dh, Frame, Sse};
use common::runs_world::{insert_run, set_status, RunKind};
use common::{http_login, insert_user};
use kubeclaw_coordinator::activity::ActivityTurn;
use kubeclaw_store::access_grant::Scope;
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum S {
    OwnerApprovals,
    DelegatedApprovals,
    OwnerActivity,
    DelegatedActivity,
    AgentRun,
    ToolCall,
}

use S::*;

const ALL: [S; 6] = [
    OwnerApprovals,
    DelegatedApprovals,
    OwnerActivity,
    DelegatedActivity,
    AgentRun,
    ToolCall,
];
/// The streams fed by a broadcast, which lag when their consumer falls behind (the approval streams read the table and never do).
const LAGGING: [S; 2] = [OwnerActivity, DelegatedActivity];
/// The streams that hold events for replay (the run streams keep nothing: every `Last-Event-ID` is a reset).
const RESUMABLE: [S; 4] = [
    OwnerApprovals,
    DelegatedApprovals,
    OwnerActivity,
    DelegatedActivity,
];

const KEEPALIVE: Duration = Duration::from_millis(150);

struct Ctx {
    aw: AW,
    run: Uuid,
    call: Uuid,
    /// An open activity entry of alice's, the source of activity events.
    entry: ActivityTurn,
    /// Counts the events emitted (names calls and flips run statuses).
    n: std::cell::Cell<u32>,
}

async fn ctx_with(
    tune: impl FnOnce(
        kubeclaw_coordinator::admin::AdminState,
    ) -> kubeclaw_coordinator::admin::AdminState,
) -> Ctx {
    let aw = world_with(None, vec![], |s| {
        tune(
            s.with_agent_run_api_enabled(true)
                .with_run_event_poll(Duration::from_millis(40))
                .with_approval_keepalive(KEEPALIVE),
        )
    })
    .await;
    dh::grant(
        &aw.w.pool,
        "bob",
        "alice",
        &[Scope::ApprovalsRead, Scope::Activity],
        "alice",
    )
    .await;
    let run = insert_run(&aw.w.pool, "alice", RunKind::Agent, None).await;
    let call = insert_run(&aw.w.pool, "alice", RunKind::ToolCall, None).await;
    let entry = open_entry(&aw, "t-main", aw.w.alice, Uuid::new_v4(), true, false);
    Ctx {
        aw,
        run,
        call,
        entry,
        n: Default::default(),
    }
}

async fn ctx() -> Ctx {
    ctx_with(|s| s).await
}

impl Ctx {
    fn path(&self, s: S) -> String {
        match s {
            OwnerApprovals => "/v1/approval-events".into(),
            DelegatedApprovals => "/v1/delegated/approval-events".into(),
            OwnerActivity => "/v1/activity/events".into(),
            DelegatedActivity => "/v1/delegated/activity/events".into(),
            AgentRun => format!("/v1/agent-runs/{}/events", self.run),
            ToolCall => format!("/v1/tool-calls/{}/events", self.call),
        }
    }

    /// The session of the stream's principal: alice for the owner and run streams, bob (the delegate) for the delegated ones.
    fn token(&self, s: S) -> String {
        match s {
            DelegatedApprovals | DelegatedActivity => self.aw.bob_token.clone(),
            _ => self.aw.w.token.clone(),
        }
    }

    async fn open(&self, s: S) -> Sse {
        self.open_with(s, &self.token(s), None).await
    }

    async fn open_with(&self, s: S, token: &str, last_event_id: Option<&str>) -> Sse {
        Sse::open_from(self.aw.w.addr, token, &self.path(s), last_event_id)
            .await
            .unwrap_or_else(|e| panic!("{s:?} refused: {e:?}"))
    }

    /// The name of the data event [`Ctx::emit`] produces on `s`.
    fn event(s: S) -> &'static str {
        match s {
            OwnerApprovals | DelegatedApprovals => "approval.created",
            OwnerActivity | DelegatedActivity => "tool.started",
            AgentRun | ToolCall => "run.updated",
        }
    }

    /// Nothing to emit: an approval stream reads the `approval_event` table, and inserting the row wrote its `created` event.
    fn approval_event(&self, _row: &kubeclaw_store::approval_request::ApprovalRow) {}

    async fn approval_row(&self) -> kubeclaw_store::approval_request::ApprovalRow {
        self.approval_row_of("alice").await
    }

    async fn approval_row_of(&self, owner: &str) -> kubeclaw_store::approval_request::ApprovalRow {
        let id = Uuid::new_v4();
        let new = kubeclaw_store::approval_request::NewApproval {
            id,
            principal: dh::uid(&self.aw.w.pool, owner).await,
            turn_id: "t".into(),
            channel_instance: "chan".into(),
            conversation_ref: "c".into(),
            tool: "mail__send".into(),
            source: json!({"kind": "capability"}),
            reasons: json!([]),
            rewritten_by: None,
            arguments_sha256: "ab".repeat(32),
            rationale: None,
            expires_at: chrono::Utc::now() + chrono::Duration::minutes(5),
            required_resources: None,
            channel_code_hash: None,
            owner_subject: None,
        };
        kubeclaw_store::approval_request::insert(&self.aw.w.pool, &new)
            .await
            .unwrap();
        kubeclaw_store::approval_request::get(&self.aw.w.pool, id)
            .await
            .unwrap()
            .unwrap()
    }

    /// Produces exactly one data event on stream `s`.
    async fn emit(&self, s: S) {
        let n = self.n.get() + 1;
        self.n.set(n);
        match s {
            OwnerApprovals | DelegatedApprovals => {
                let row = self.approval_row().await;
                self.approval_event(&row);
            }
            OwnerActivity | DelegatedActivity => {
                self.entry
                    .tap()
                    .tool_started(&format!("c{n}"), None, "echo__a", None, &json!({}));
            }
            AgentRun | ToolCall => {
                let run = if s == AgentRun { self.run } else { self.call };
                // A status change is the event: flip between `pending` and `running`.
                let now: String = sqlx::query_scalar("SELECT status FROM agent_run WHERE id = $1")
                    .bind(run)
                    .fetch_one(&self.aw.w.pool)
                    .await
                    .unwrap();
                set_status(
                    &self.aw.w.pool,
                    run,
                    if now == "running" {
                        "pending"
                    } else {
                        "running"
                    },
                )
                .await;
            }
        }
    }

    /// Enough events, emitted without yielding, to overflow every broadcast a stream listens to.
    async fn flood(&self, s: S) {
        match s {
            OwnerActivity | DelegatedActivity => {
                let flood = open_entry(
                    &self.aw,
                    &format!("t-flood-{}", Uuid::new_v4()),
                    self.aw.w.alice,
                    Uuid::new_v4(),
                    true,
                    false,
                );
                for n in 0..1700 {
                    flood
                        .tap()
                        .tool_started(&format!("f{n}"), None, "echo__a", None, &json!({}));
                }
            }
            _ => {
                // Each inserted row writes a `created` event.
                for _ in 0..600 {
                    self.approval_row().await;
                }
            }
        }
    }
}

fn seq_of(f: &Frame) -> u64 {
    let id =
        f.id.as_deref()
            .unwrap_or_else(|| panic!("{} has no id", f.name));
    // The approval streams' ids are the decimal ids of the event table; the others are `<epoch>-<seq>`.
    id.rsplit_once('-')
        .map_or(id, |(_, s)| s)
        .parse()
        .unwrap_or_else(|_| panic!("{} id {id} is not <epoch>-<seq> or a decimal", f.name))
}

fn epoch_of(f: &Frame) -> String {
    let id = f.id.as_deref().expect("an id");
    id.rsplit_once('-')
        .map_or_else(String::new, |(e, _)| e.to_string())
}

/// The frame must be a data frame of `name`: an id, an object body.
fn assert_data(s: S, f: &Frame, name: &str) {
    assert_eq!(f.name, name, "{s:?}");
    assert!(f.id.is_some(), "{s:?}: {} carries no id", f.name);
    assert!(
        f.data.is_object(),
        "{s:?}: {} payload is not an object: {}",
        f.name,
        f.data
    );
}

#[tokio::test]
async fn a_fresh_stream_starts_with_a_snapshot_and_every_data_frame_has_an_increasing_id() {
    let c = ctx().await;
    for s in ALL {
        let mut sse = c.open(s).await;
        let snap = sse.next().await;
        assert_data(s, &snap, "snapshot");
        let mut last = seq_of(&snap);
        for _ in 0..3 {
            c.emit(s).await;
            let f = sse.next().await;
            assert_data(s, &f, Ctx::event(s));
            assert!(
                seq_of(&f) > last,
                "{s:?}: ids count up ({last} then {})",
                seq_of(&f)
            );
            last = seq_of(&f);
            assert_eq!(
                epoch_of(&f),
                epoch_of(&snap),
                "{s:?}: one epoch per stream source (none on the table streams)"
            );
        }
    }
}

#[tokio::test]
async fn a_stream_sends_keepalive_comments() {
    let c = ctx().await;
    for s in ALL {
        let mut sse = c.open(s).await;
        sse.keepalives(2).await;
    }
}

#[tokio::test]
async fn resume_delivers_exactly_the_events_missed_and_no_snapshot() {
    let c = ctx().await;
    for s in RESUMABLE {
        let mut first = c.open(s).await;
        assert_eq!(first.next().await.name, "snapshot");
        c.emit(s).await;
        c.emit(s).await;
        let (a, b) = (first.next().await, first.next().await);
        assert_data(s, &b, Ctx::event(s));
        drop(first);
        // Two events while the client is away.
        c.emit(s).await;
        c.emit(s).await;
        let mut second = c.open_with(s, &c.token(s), b.id.as_deref()).await;
        let (m1, m2) = (second.next().await, second.next().await);
        for m in [&m1, &m2] {
            assert_data(s, m, Ctx::event(s));
        }
        assert!(
            seq_of(&a) < seq_of(&b) && seq_of(&b) < seq_of(&m1) && seq_of(&m1) < seq_of(&m2),
            "{s:?}: the replay continues the ids"
        );
        // The sentinel is the next frame: nothing was replayed twice.
        c.emit(s).await;
        let sentinel = second.next().await;
        assert_data(s, &sentinel, Ctx::event(s));
        assert!(
            seq_of(&sentinel) > seq_of(&m2),
            "{s:?}: the frame after the replay is new, not a repeat"
        );
    }
}

#[tokio::test]
async fn resuming_from_the_newest_id_replays_nothing() {
    let c = ctx().await;
    for s in RESUMABLE {
        let mut first = c.open(s).await;
        first.next().await;
        c.emit(s).await;
        let newest = first.next().await;
        drop(first);
        let mut second = c.open_with(s, &c.token(s), newest.id.as_deref()).await;
        c.emit(s).await;
        let f = second.next().await;
        assert_data(s, &f, Ctx::event(s));
        assert!(seq_of(&f) > seq_of(&newest), "{s:?}");
    }
}

/// `reset {reason}` first (a control frame: no id), then a `snapshot` with an id, and the stream is still open and delivering.
async fn assert_reset_then_snapshot(c: &Ctx, s: S, sse: &mut Sse, reason: &str) {
    let reset = sse.next().await;
    assert_eq!(
        (reset.name.as_str(), reset.data["reason"].as_str()),
        ("reset", Some(reason)),
        "{s:?}"
    );
    assert!(reset.id.is_none(), "{s:?}: a reset carries no id");
    assert_eq!(reset.data.as_object().unwrap().len(), 1);
    let snap = sse.next().await;
    assert_data(s, &snap, "snapshot");
    c.emit(s).await;
    let sentinel = sse.next().await;
    assert_data(s, &sentinel, Ctx::event(s));
    assert!(
        seq_of(&sentinel) > seq_of(&snap),
        "{s:?}: the event after the snapshot is newer than it"
    );
}

#[tokio::test]
async fn an_id_the_server_cannot_honour_is_a_reset_then_a_snapshot_and_the_stream_stays_open() {
    let c = ctx().await;
    for s in ALL {
        let epoch = epoch_of(&c.open(s).await.next().await);
        let run_stream = !RESUMABLE.contains(&s);
        let mut cases = vec![
            ("garbage".to_string(), "unknown_id"),
            (format!("{epoch}-notanumber"), "unknown_id"),
            // Another process's id; on a run stream an id that is not of the run namespace is simply not one of its ids.
            (
                "deadbeefdeadbeef-1".to_string(),
                if run_stream { "unknown_id" } else { "restart" },
            ),
        ];
        if run_stream {
            cases.push(("run-deadbeefdeadbeef-1".to_string(), "restart"));
        }
        // An id the server never issued: in the future where it keeps events, simply gone where it keeps none.
        cases.push((
            format!("{epoch}-999999999"),
            if RESUMABLE.contains(&s) {
                "unknown_id"
            } else {
                "expired"
            },
        ));
        if matches!(s, OwnerApprovals | DelegatedApprovals) {
            // A table id ahead of the head.
            cases.push(("999999999".to_string(), "unknown_id"));
        }
        if !RESUMABLE.contains(&s) {
            cases.push((format!("{epoch}-1"), "expired"));
        }
        for (header, reason) in cases {
            let mut sse = c.open_with(s, &c.token(s), Some(&header)).await;
            assert_reset_then_snapshot(&c, s, &mut sse, reason).await;
        }
    }
}

#[tokio::test]
async fn a_forced_lag_is_a_reset_then_a_snapshot_never_a_close() {
    let c = ctx().await;
    for s in ALL {
        let mut sse = c.open(s).await;
        assert_eq!(sse.next().await.name, "snapshot");
        c.flood(s).await;
        if LAGGING.contains(&s) {
            assert_reset_then_snapshot(&c, s, &mut sse, "lagged").await;
        } else if matches!(s, OwnerApprovals | DelegatedApprovals) {
            // Served from the table: the 600 created events of the flood arrive in order, then the next one; never a reset.
            for _ in 0..600 {
                assert_eq!(sse.next().await.name, "approval.created", "{s:?}");
            }
            c.emit(s).await;
            assert_eq!(sse.next().await.name, "approval.created", "{s:?}");
        } else {
            // A run stream listens to the process-wide approvals journal, so a lag may be nothing of its run's: it looks at its run
            // again instead of telling the client to reset. The event after the flood is the next frame (a reset would come first).
            c.emit(s).await;
            let next = sse.next().await;
            assert_data(s, &next, "run.updated");
        }
    }
}

/// How a credential ends.
#[derive(Clone, Copy, Debug)]
enum End {
    Logout,
    PasswordChange,
    Disabled,
    KeyRevoked,
}

async fn post(c: &Ctx, token: &str, path: &str, body: Value) -> u16 {
    c.aw.w
        .http
        .post(format!("http://{}{path}", c.aw.w.addr))
        .bearer_auth(token)
        .json(&body)
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

/// A user of its own (so ending its credential disturbs nobody), owning a run of each kind and delegating to nobody; a delegate stream
/// needs a grant to be useful, so the user also receives alice's.
async fn throwaway(c: &Ctx, name: &str) -> (PrincipalId, String) {
    let user = insert_user(&c.aw.w.pool, name).await;
    seed_password(&c.aw.w.pool, user).await;
    dh::grant(
        &c.aw.w.pool,
        name,
        "alice",
        &[Scope::ApprovalsRead, Scope::Activity],
        "alice",
    )
    .await;
    (user, http_login(c.aw.w.addr, name, PASSWORD).await)
}

async fn mint_key_for(c: &Ctx, session: &str, body: Value) -> (String, String) {
    let r =
        c.aw.w
            .http
            .post(format!("http://{}/v1/api-keys", c.aw.w.addr))
            .bearer_auth(session)
            .json(&body)
            .send()
            .await
            .unwrap();
    assert_eq!(r.status(), 201);
    let v: Value = r.json().await.unwrap();
    (
        v["id"].as_str().unwrap().to_string(),
        v["key"].as_str().unwrap().to_string(),
    )
}

fn path_for(s: S, run: Uuid, call: Uuid) -> String {
    match s {
        AgentRun => format!("/v1/agent-runs/{run}/events"),
        ToolCall => format!("/v1/tool-calls/{call}/events"),
        OwnerApprovals => "/v1/approval-events".into(),
        DelegatedApprovals => "/v1/delegated/approval-events".into(),
        OwnerActivity => "/v1/activity/events".into(),
        DelegatedActivity => "/v1/delegated/activity/events".into(),
    }
}

async fn assert_expires(sse: &mut Sse, what: &str) {
    loop {
        let f = sse.next().await;
        if f.name == "session_expired" {
            assert!(f.id.is_none() && f.data == json!({}), "{what}: {}", f.data);
            break;
        }
    }
    assert!(
        sse.closed_within(Duration::from_secs(30)).await,
        "{what}: the stream closes after session_expired"
    );
}

#[tokio::test]
async fn a_credential_that_ends_sends_session_expired_and_then_closes_the_stream() {
    let c = ctx().await;
    let mut n = 0;
    for s in ALL {
        for end in [
            End::Logout,
            End::PasswordChange,
            End::Disabled,
            End::KeyRevoked,
        ] {
            // A key opens the owner approvals stream (an approvals key) and the run streams (a plain key); the others take sessions.
            let key_body = match s {
                OwnerApprovals => Some(json!({"name": "k", "approvals": true})),
                AgentRun | ToolCall => Some(json!({"name": "k"})),
                _ => None,
            };
            if matches!(end, End::KeyRevoked) && key_body.is_none() {
                continue;
            }
            n += 1;
            let name = format!("cu{n}");
            let (user, session) = throwaway(&c, &name).await;
            let run = insert_run(&c.aw.w.pool, &name, RunKind::Agent, None).await;
            let call = insert_run(&c.aw.w.pool, &name, RunKind::ToolCall, None).await;
            let what = format!("{s:?} / {end:?}");
            let (credential, key_id) = match (end, &key_body) {
                (End::KeyRevoked, Some(body)) => {
                    let (id, key) = mint_key_for(&c, &session, body.clone()).await;
                    (key, Some(id))
                }
                _ => (session.clone(), None),
            };
            let mut sse = Sse::open(c.aw.w.addr, &credential, &path_for(s, run, call))
                .await
                .unwrap_or_else(|e| panic!("{what}: {e:?}"));
            assert_eq!(sse.next().await.name, "snapshot", "{what}");
            match end {
                End::Logout => {
                    let r =
                        c.aw.w
                            .http
                            .delete(format!("http://{}/v1/session", c.aw.w.addr))
                            .bearer_auth(&session)
                            .send()
                            .await
                            .unwrap();
                    assert_eq!(r.status(), 204, "{what}");
                }
                End::PasswordChange => {
                    let other = http_login(c.aw.w.addr, &name, PASSWORD).await;
                    let status = post(&c, &other, "/v1/password", json!({"current_password": PASSWORD, "new_password": "another long passphrase"})).await;
                    assert!(status == 200 || status == 204, "{what}: {status}");
                }
                End::Disabled => {
                    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
                        .bind(user.0)
                        .execute(&c.aw.w.pool)
                        .await
                        .unwrap();
                }
                End::KeyRevoked => {
                    let r =
                        c.aw.w
                            .http
                            .delete(format!(
                                "http://{}/v1/api-keys/{}",
                                c.aw.w.addr,
                                key_id.unwrap()
                            ))
                            .bearer_auth(&session)
                            .send()
                            .await
                            .unwrap();
                    assert_eq!(r.status(), 204, "{what}");
                }
            }
            assert_expires(&mut sse, &what).await;
        }
    }
}

#[tokio::test]
async fn a_caller_at_its_cap_gets_429_with_retry_after_and_a_slot_frees_when_a_stream_closes() {
    let c = ctx_with(|s| {
        s.with_approval_stream_caps(10, 1)
            .with_activity_stream_caps(10, 1)
            .with_run_stream_caps(10, 1)
    })
    .await;
    for s in ALL {
        let held = c.open(s).await;
        let refused =
            c.aw.w
                .http
                .get(format!("http://{}{}", c.aw.w.addr, c.path(s)))
                .bearer_auth(c.token(s))
                .send()
                .await
                .unwrap();
        assert_eq!(refused.status(), 429, "{s:?}");
        assert!(
            refused.headers().get("retry-after").is_some(),
            "{s:?}: Retry-After"
        );
        let v: Value = refused.json().await.unwrap();
        assert_eq!(v["code"], "too_many_streams", "{s:?}");
        drop(held);
        // The slot frees when the server notices the client is gone (at its next frame or keepalive).
        let mut freed = false;
        for _ in 0..100 {
            if Sse::open(c.aw.w.addr, &c.token(s), &c.path(s))
                .await
                .is_ok()
            {
                freed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(freed, "{s:?}: the slot is not freed");
    }
}

#[tokio::test]
async fn payloads_of_every_frame_are_json_objects() {
    let c = ctx().await;
    for s in ALL {
        let mut sse = c.open(s).await;
        let snap = sse.next().await;
        assert!(snap.data.is_object(), "{s:?}");
        c.emit(s).await;
        let ev = sse.next().await;
        assert!(ev.data.is_object(), "{s:?}");
    }
}

// ------------------------------------------------------------------------------------------------------ delegated: D13 and O6

async fn add_user(c: &Ctx, name: &str) {
    let user = insert_user(&c.aw.w.pool, name).await;
    seed_password(&c.aw.w.pool, user).await;
}

/// A frame of `s` that belongs to alice, by the `user` label every delegated frame carries.
fn is_alices(f: &Frame) -> bool {
    f.data["user"]["username"] == "alice"
}

#[tokio::test]
async fn a_replay_applies_the_grants_as_they_are_now() {
    let c = ctx().await;
    add_user(&c, "carol").await;
    let carol_entry = open_entry(
        &c.aw,
        "t-carol",
        PrincipalId(dh::uid(&c.aw.w.pool, "carol").await),
        Uuid::new_v4(),
        true,
        false,
    );
    dh::grant(
        &c.aw.w.pool,
        "bob",
        "carol",
        &[Scope::ApprovalsRead, Scope::Activity],
        "carol",
    )
    .await;
    for s in [DelegatedApprovals, DelegatedActivity] {
        let mut first = c.open(s).await;
        first.next().await;
        c.emit(s).await;
        let seen = first.next().await;
        assert!(is_alices(&seen), "{s:?}: {}", seen.data);
        drop(first);
        // While bob is away alice's grant ends and alice has two more events; carol (still granted) has one.
        let alices = dh::grant_id_of(&c.aw.w.pool, "bob", "alice").await;
        dh::revoke(&c.aw.w.pool, alices, "alice").await;
        c.emit(s).await;
        c.emit(s).await;
        if s == DelegatedActivity {
            carol_entry
                .tap()
                .tool_started("carol-call", None, "echo__a", None, &json!({}));
        } else {
            let row = c.approval_row_of("carol").await;
            c.approval_event(&row);
        }
        let mut second = c.open_with(s, &c.token(s), seen.id.as_deref()).await;
        let f = second.next().await;
        assert!(!is_alices(&f) && f.name == Ctx::event(s), "{s:?}: the first replayed frame is carol's, alice's revoked events are not replayed: {} {}", f.name, f.data);
        assert_eq!(f.data["user"]["username"], "carol", "{s:?}");
        // Restore alice's grant for the next stream; carol's stays.
        dh::grant(
            &c.aw.w.pool,
            "bob",
            "alice",
            &[Scope::ApprovalsRead, Scope::Activity],
            "alice",
        )
        .await;
    }
}

async fn audit_rows(c: &Ctx, resource: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource = $1")
        .bind(resource)
        .fetch_one(&c.aw.w.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn each_open_of_a_delegated_stream_writes_one_read_row_and_a_reset_snapshot_or_replay_none() {
    let c = ctx().await;
    for (s, resource) in [
        (DelegatedApprovals, "delegated:approvals"),
        (DelegatedActivity, "delegated:activity"),
    ] {
        let lagging = LAGGING.contains(&s);
        let before = audit_rows(&c, resource).await;
        let mut sse = c.open(s).await;
        let snap = sse.next().await;
        assert_eq!(
            audit_rows(&c, resource).await,
            before + 1,
            "{s:?}: one row at open"
        );
        // A lag, its reset and snapshot, and an event: no row.
        if lagging {
            c.flood(s).await;
            let reset = sse.next().await;
            assert_eq!(reset.data["reason"], "lagged");
            assert_eq!(sse.next().await.name, "snapshot");
        }
        c.emit(s).await;
        assert_eq!(sse.next().await.name, Ctx::event(s));
        assert_eq!(
            audit_rows(&c, resource).await,
            before + 1,
            "{s:?}: the resync and the events write none"
        );
        drop(sse);
        // A resumed open is one read again; a reset-and-snapshot open too.
        let mut resumed = c.open_with(s, &c.token(s), snap.id.as_deref()).await;
        resumed.next().await;
        assert_eq!(audit_rows(&c, resource).await, before + 2, "{s:?}");
        let mut reset = c.open_with(s, &c.token(s), Some("garbage")).await;
        assert_eq!(reset.next().await.name, "reset");
        assert_eq!(audit_rows(&c, resource).await, before + 3, "{s:?}");
    }
}

// ------------------------------------------------------------------------------------------------------ replay isolation, crafted ids, caps

#[tokio::test]
async fn an_owners_replay_never_contains_another_users_events() {
    let c = ctx().await;
    let mut first = c.open(OwnerApprovals).await;
    let snap = first.next().await;
    let resume = snap.id.clone().expect("the snapshot id");
    let mut mine = Vec::new();
    for owner in ["alice", "bob", "alice", "bob", "alice"] {
        let row = c.approval_row_of(owner).await;
        if owner == "alice" {
            mine.push(row.id.to_string());
        }
        c.approval_event(&row);
    }
    let mut replay = c
        .open_with(OwnerApprovals, &c.token(OwnerApprovals), Some(&resume))
        .await;
    // The last of alice's three is the sentinel: everything replayed arrives before it.
    let mut got = Vec::new();
    while got.len() < mine.len() {
        let f = replay.next().await;
        assert_eq!(
            f.name, "approval.created",
            "a replay has no snapshot or reset"
        );
        got.push(f.data["id"].as_str().unwrap().to_string());
    }
    assert_eq!(got, mine, "exactly alice's events, in order, none of bob's");
    // Live too: bob's event is not delivered, alice's next one is the very next frame.
    c.approval_event(&c.approval_row_of("bob").await);
    let live = c.approval_row_of("alice").await;
    c.approval_event(&live);
    assert_eq!(replay.next().await.data["id"], live.id.to_string());
}

#[tokio::test]
async fn a_crafted_last_event_id_is_a_reset_and_a_snapshot_on_every_stream_never_an_error_or_a_hang(
) {
    let c = ctx().await;
    for s in ALL {
        let epoch = epoch_of(&c.open(s).await.next().await);
        let huge = "9".repeat(4000);
        let cases: Vec<(Vec<u8>, &str)> = vec![
            // Parses, but names an event never issued.
            (
                format!("{epoch}-18446744073709551615").into_bytes(),
                if RESUMABLE.contains(&s) {
                    "unknown_id"
                } else {
                    "expired"
                },
            ),
            // Overflows a u64, is a very long digit string, a very long epoch.
            (
                format!("{epoch}-18446744073709551616").into_bytes(),
                "unknown_id",
            ),
            (format!("{epoch}-{huge}").into_bytes(), "unknown_id"),
            (
                format!("{}-1", "a".repeat(4000)).into_bytes(),
                if RESUMABLE.contains(&s) {
                    "restart"
                } else {
                    "unknown_id"
                },
            ),
            // Not ASCII at all (obs-text bytes are legal in a header value).
            (b"\xff\xfe\xfd-1".to_vec(), "unknown_id"),
            (format!("{epoch}-\u{e9}").into_bytes(), "unknown_id"),
            (b"-".to_vec(), "unknown_id"),
            (b"".to_vec(), "unknown_id"),
        ];
        for (header, reason) in cases {
            let mut sse = Sse::open_from_bytes(c.aw.w.addr, &c.token(s), &c.path(s), Some(&header))
                .await
                .unwrap_or_else(|e| panic!("{s:?} {header:?}: {e:?}"));
            assert_reset_then_snapshot(&c, s, &mut sse, reason).await;
        }
    }
}

#[tokio::test]
async fn the_global_cap_of_a_family_answers_429_with_retry_after_while_the_per_principal_cap_has_room(
) {
    let c = ctx_with(|s| {
        s.with_approval_stream_caps(1, 4)
            .with_activity_stream_caps(1, 4)
            .with_run_stream_caps(1, 4)
    })
    .await;
    for s in ALL {
        // The previous stream of a shared family may still be closing: wait for a free slot.
        let mut held = None;
        for _ in 0..100 {
            if let Ok(sse) = Sse::open(c.aw.w.addr, &c.token(s), &c.path(s)).await {
                held = Some(sse);
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let held = held.unwrap_or_else(|| panic!("{s:?}: no slot freed"));
        let refused =
            c.aw.w
                .http
                .get(format!("http://{}{}", c.aw.w.addr, c.path(s)))
                .bearer_auth(c.token(s))
                .send()
                .await
                .unwrap();
        assert_eq!(refused.status(), 429, "{s:?}");
        assert!(
            refused.headers().get("retry-after").is_some(),
            "{s:?}: Retry-After"
        );
        let v: Value = refused.json().await.unwrap();
        assert_eq!(v["code"], "too_many_streams", "{s:?}");
        drop(held);
    }
}
