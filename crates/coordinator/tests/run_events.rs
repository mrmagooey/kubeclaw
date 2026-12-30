//! Cycle E (docs/specs/2026-12-06-v2-api-consistency.md O10, finding F-04): `GET /v1/agent-runs/:id/events`,
//! `GET /v1/tool-calls/:id/events` and the `.../approval` routes. alice owns the runs, bob is another user. Runs are rows written through the
//! store and moved through their statuses (the stream polls them); the protocol assertions shared by every stream are `sse_protocol.rs`'s.

mod common;

use std::time::Duration;

use common::activity_world::{world_with, AW};
use common::delegated_http::{self as dh, Frame, Next, Sse};
use common::runs_world::{insert_run, park, set_status, unpark, RunKind};
use serde_json::{json, Value};
use uuid::Uuid;

const MARKER: &str = "ARGS-MARKER-7731";

struct World {
    aw: AW,
    /// alice's keys: the one that starts the runs, another plain one, one with `approvals`, and a tool-scoped one.
    starter: (Uuid, String),
    other: (Uuid, String),
    approver: (Uuid, String),
    scoped: (Uuid, String),
}

async fn mint(aw: &AW, body: Value) -> (Uuid, String) {
    let r =
        aw.w.http
            .post(format!("http://{}/v1/api-keys", aw.w.addr))
            .bearer_auth(&aw.w.token)
            .json(&body)
            .send()
            .await
            .unwrap();
    assert_eq!(r.status(), 201, "{body}");
    let v: Value = r.json().await.unwrap();
    (
        v["id"].as_str().unwrap().parse().unwrap(),
        v["key"].as_str().unwrap().to_string(),
    )
}

async fn world() -> World {
    let aw = world_with(None, vec![], |s| {
        s.with_agent_run_api_enabled(true)
            .with_run_event_poll(Duration::from_millis(40))
            .with_approval_keepalive(Duration::from_millis(300))
    })
    .await;
    let starter = mint(&aw, json!({"name": "starter"})).await;
    let other = mint(&aw, json!({"name": "other"})).await;
    let approver = mint(&aw, json!({"name": "approver", "approvals": true})).await;
    let scoped = mint(&aw, json!({"name": "scoped", "tools": ["mail__send"]})).await;
    World {
        aw,
        starter,
        other,
        approver,
        scoped,
    }
}

impl World {
    fn pool(&self) -> &sqlx::PgPool {
        &self.aw.w.pool
    }

    async fn get(&self, token: &str, path: &str) -> (u16, Value) {
        dh::get(self.aw.w.addr, token, path).await
    }

    async fn open(&self, token: &str, path: &str) -> Sse {
        Sse::open(self.aw.w.addr, token, path)
            .await
            .unwrap_or_else(|e| panic!("{path} refused: {e:?}"))
    }

    /// A run of alice's of `kind` started by `key`, parked on an approval for `mail__send` (arguments carry [`MARKER`]).
    async fn parked(&self, kind: RunKind, key: Option<&(Uuid, String)>) -> (Uuid, Uuid) {
        let run = insert_run(self.pool(), "alice", kind, key.map(|k| (k.0, "k"))).await;
        let approval = park(self.pool(), run, "alice", "mail__send", MARKER).await;
        (run, approval)
    }
}

/// Reads frames until one named `name` arrives; returns it (the frames before it are returned too).
async fn until(sse: &mut Sse, name: &str) -> (Vec<Frame>, Frame) {
    let mut before = Vec::new();
    loop {
        let f = sse.next().await;
        if f.name == name {
            return (before, f);
        }
        before.push(f);
    }
}

fn seq_of(f: &Frame) -> u64 {
    f.id.as_deref()
        .and_then(|i| i.rsplit_once('-'))
        .and_then(|(_, s)| s.parse().ok())
        .unwrap_or_else(|| panic!("frame {} has no id", f.name))
}

async fn status_sequence(kind: RunKind) {
    let w = world().await;
    let run = insert_run(w.pool(), "alice", kind, Some((w.starter.0, "starter"))).await;
    let path = format!("{}/{run}/events", kind.base());
    let mut sse = w.open(&w.aw.w.token, &path).await;
    let snap = sse.next().await;
    assert_eq!(snap.name, "snapshot");
    assert_eq!(
        (
            snap.data["id"].as_str(),
            snap.data["status"].as_str(),
            snap.data["terminal"].as_bool()
        ),
        (Some(run.to_string().as_str()), Some("pending"), Some(false))
    );
    assert_eq!(snap.data["user"]["username"], "alice");
    // The run starts, parks on an approval, is resolved, and ends.
    set_status(w.pool(), run, "running").await;
    let f = sse.next().await;
    assert_eq!(
        (f.name.as_str(), f.data["status"].as_str()),
        ("run.updated", Some("running"))
    );
    let approval = park(w.pool(), run, "alice", "mail__send", MARKER).await;
    let f = sse.next().await;
    assert_eq!(
        (f.name.as_str(), f.data["status"].as_str()),
        ("run.updated", Some("waiting"))
    );
    assert_eq!(f.data["pending_approval_id"], approval.to_string());
    let created = sse.next().await;
    assert_eq!(created.name, "approval.created");
    assert_eq!(created.data["id"], approval.to_string());
    assert_eq!(created.data["status"], "pending");
    assert_eq!(created.data["tool"], "mail__send");
    assert!(
        created.data["arguments"].to_string().contains(MARKER),
        "the owner's session sees the arguments: {}",
        created.data
    );
    unpark(w.pool(), run, approval).await;
    let resolved = sse.next().await;
    assert_eq!(
        (resolved.name.as_str(), resolved.data["status"].as_str()),
        ("approval.resolved", Some("denied"))
    );
    assert!(
        resolved.data.get("arguments").is_none() && !resolved.data.to_string().contains(MARKER)
    );
    // `unpark` writes the decision and then the status as two statements, and the stream reports the states it observes: a look
    // between them sees the run still `waiting` with nothing pending, one more `run.updated` before the one that shows it running.
    let mut f = sse.next().await;
    if f.name == "run.updated"
        && f.data["status"].as_str() == Some("waiting")
        && f.data["pending_approval_id"].is_null()
    {
        f = sse.next().await;
    }
    assert_eq!(
        (
            f.name.as_str(),
            f.data["status"].as_str(),
            f.data["pending_approval_id"].is_null()
        ),
        ("run.updated", Some("running"), true)
    );
    set_status(w.pool(), run, "completed").await;
    let last = sse.next().await;
    assert_eq!(
        (
            last.name.as_str(),
            last.data["status"].as_str(),
            last.data["terminal"].as_bool()
        ),
        ("run.updated", Some("completed"), Some(true))
    );
    assert!(
        sse.closed_within(Duration::from_secs(30)).await,
        "a normal close follows the terminal run.updated"
    );
    for f in [&snap, &last] {
        assert!(f.id.is_some());
    }
    assert!(seq_of(&last) > seq_of(&snap), "ids count up");
}

#[tokio::test]
async fn an_agent_run_stream_follows_its_statuses_through_parking_to_the_end() {
    status_sequence(RunKind::Agent).await;
}

#[tokio::test]
async fn a_tool_call_stream_follows_its_statuses_through_parking_to_the_end() {
    status_sequence(RunKind::ToolCall).await;
}

#[tokio::test]
async fn a_run_that_is_already_over_gets_a_snapshot_and_the_final_update_and_a_close() {
    let w = world().await;
    let run = insert_run(w.pool(), "alice", RunKind::Agent, None).await;
    set_status(w.pool(), run, "failed").await;
    let mut sse = w
        .open(&w.aw.w.token, &format!("/v1/agent-runs/{run}/events"))
        .await;
    let (snap, last) = (sse.next().await, sse.next().await);
    assert_eq!(
        (snap.name.as_str(), snap.data["terminal"].as_bool()),
        ("snapshot", Some(true))
    );
    assert_eq!(
        (last.name.as_str(), last.data["terminal"].as_bool()),
        ("run.updated", Some(true))
    );
    assert!(sse.closed_within(Duration::from_secs(30)).await);
}

#[tokio::test]
async fn a_stream_opened_while_the_run_is_parked_announces_the_approval_after_the_snapshot() {
    let w = world().await;
    let (run, approval) = w.parked(RunKind::Agent, Some(&w.starter)).await;
    let mut sse = w
        .open(&w.starter.1, &format!("/v1/agent-runs/{run}/events"))
        .await;
    let snap = sse.next().await;
    assert_eq!(
        (snap.name.as_str(), snap.data["status"].as_str()),
        ("snapshot", Some("waiting"))
    );
    assert_eq!(snap.data["pending_approval_id"], approval.to_string());
    let created = sse.next().await;
    assert_eq!(created.name, "approval.created");
    assert!(
        created.data["arguments"].to_string().contains(MARKER),
        "the key that started the run sees the arguments"
    );
}

#[tokio::test]
async fn who_may_open_a_run_stream_is_who_may_get_the_run() {
    let w = world().await;
    let run = insert_run(
        w.pool(),
        "alice",
        RunKind::Agent,
        Some((w.starter.0, "starter")),
    )
    .await;
    let call = insert_run(
        w.pool(),
        "alice",
        RunKind::ToolCall,
        Some((w.scoped.0, "scoped")),
    )
    .await;
    let run_path = format!("/v1/agent-runs/{run}/events");
    let call_path = format!("/v1/tool-calls/{call}/events");
    let addr = w.aw.w.addr;
    // The owner's session, any of the owner's keys; a tool-scoped key only on tool calls.
    for token in [&w.aw.w.token, &w.starter.1, &w.other.1, &w.approver.1] {
        assert!(Sse::open(addr, token, &run_path).await.is_ok());
    }
    for token in [&w.aw.w.token, &w.scoped.1, &w.other.1] {
        assert!(Sse::open(addr, token, &call_path).await.is_ok());
    }
    let (status, v) = Sse::open(addr, &w.scoped.1, &run_path).await.err().unwrap();
    assert_eq!((status, v["code"].as_str()), (403, Some("key_scope")));
    // Another user's id is the same 404 as a missing one, a malformed one, and the other kind's.
    let missing = format!("/v1/agent-runs/{}/events", Uuid::new_v4());
    for (token, path) in [
        (&w.aw.bob_token, run_path.as_str()),
        (&w.aw.w.token, missing.as_str()),
        (&w.aw.w.token, "/v1/agent-runs/not-an-id/events"),
        (
            &w.aw.w.token,
            call_path.replace("tool-calls", "agent-runs").as_str(),
        ),
    ] {
        let (status, v) = Sse::open(addr, token, path)
            .await
            .err()
            .unwrap_or_else(|| panic!("{path} opened"));
        assert_eq!(
            (status, v["code"].as_str()),
            (404, Some("not_found")),
            "{path}"
        );
    }
    let (status, v) = Sse::open(addr, &w.aw.w.token, &format!("{run_path}?x=1"))
        .await
        .err()
        .unwrap();
    assert_eq!(
        (status, v["code"].as_str()),
        (400, Some("unknown_parameter"))
    );
    let anon = reqwest::get(format!("http://{addr}{run_path}"))
        .await
        .unwrap();
    assert_eq!(anon.status(), 401);
}

#[tokio::test]
async fn the_pending_approval_with_arguments_goes_to_the_starting_key_the_owner_and_an_approvals_key_only(
) {
    let w = world().await;
    for kind in [RunKind::Agent, RunKind::ToolCall] {
        let starter = if kind == RunKind::ToolCall {
            &w.scoped
        } else {
            &w.starter
        };
        let (run, approval) = w.parked(kind, Some(starter)).await;
        let path = format!("{}/{run}/approval", kind.base());
        // Arguments exactly where the rules say.
        for token in [&w.aw.w.token, &starter.1, &w.approver.1] {
            let (status, v) = w.get(token, &path).await;
            assert_eq!(status, 200, "{kind:?}: {v}");
            assert_eq!(
                (v["id"].as_str(), v["status"].as_str(), v["tool"].as_str()),
                (
                    Some(approval.to_string().as_str()),
                    Some("pending"),
                    Some("mail__send")
                )
            );
            assert!(v["arguments"].to_string().contains(MARKER), "{kind:?}: {v}");
            assert_eq!(v["arguments_sha256"], "ef".repeat(32));
        }
        // Everyone else: 404 and not a trace of the arguments.
        for token in [&w.other.1, &w.aw.bob_token] {
            let (status, v) = w.get(token, &path).await;
            assert_eq!(
                (status, v["code"].as_str()),
                (404, Some("not_found")),
                "{kind:?}"
            );
            assert!(!v.to_string().contains(MARKER));
        }
        let (status, v) = w
            .get(
                &w.aw.w.token,
                &format!("{}/{}/approval", kind.base(), Uuid::new_v4()),
            )
            .await;
        assert_eq!((status, v["code"].as_str()), (404, Some("not_found")));
    }
    // A run that is not parked has no approval, for the key that started it too.
    let idle = insert_run(
        w.pool(),
        "alice",
        RunKind::Agent,
        Some((w.starter.0, "starter")),
    )
    .await;
    let (status, v) = w
        .get(&w.starter.1, &format!("/v1/agent-runs/{idle}/approval"))
        .await;
    assert_eq!((status, v["code"].as_str()), (404, Some("not_found")));
    // A tool-scoped key has no access to agent runs at all.
    let (run, _) = w.parked(RunKind::Agent, Some(&w.starter)).await;
    let (status, v) = w
        .get(&w.scoped.1, &format!("/v1/agent-runs/{run}/approval"))
        .await;
    assert_eq!((status, v["code"].as_str()), (403, Some("key_scope")));
    let anon = reqwest::get(format!(
        "http://{}/v1/agent-runs/{run}/approval",
        w.aw.w.addr
    ))
    .await
    .unwrap();
    assert_eq!(anon.status(), 401);
}

/// Reads every frame until the server closes the stream (the caller ended the run first, so the close is the sentinel).
async fn until_closed(sse: &mut Sse) -> Vec<Frame> {
    let mut frames = Vec::new();
    loop {
        match sse.poll_next(Duration::from_secs(30)).await {
            Next::Frame(f) => frames.push(f),
            Next::Closed => return frames,
            Next::Timeout => panic!("the stream neither sent a frame nor closed within 30 s"),
        }
    }
}

#[tokio::test]
async fn a_key_that_did_not_start_the_run_gets_no_approval_frames_at_all() {
    let w = world().await;
    let run = insert_run(
        w.pool(),
        "alice",
        RunKind::Agent,
        Some((w.starter.0, "starter")),
    )
    .await;
    let mut other = w
        .open(&w.other.1, &format!("/v1/agent-runs/{run}/events"))
        .await;
    assert_eq!(other.next().await.name, "snapshot");
    let approval = park(w.pool(), run, "alice", "TOOL-MARK-5521", MARKER).await;
    sqlx::query("UPDATE approval_request SET rationale = 'RATIONALE-MARK-5521', reasons = '[\"REASON-MARK-5521\"]' WHERE id = $1")
        .bind(approval)
        .execute(w.pool())
        .await
        .unwrap();
    // The run object shows the plain GET's view of a waiting run.
    let waiting = other.next().await;
    assert_eq!(
        (waiting.name.as_str(), waiting.data["status"].as_str()),
        ("run.updated", Some("waiting"))
    );
    assert_eq!(waiting.data["pending_approval_id"], approval.to_string());
    // Sentinel: the run ends, the stream closes; everything in between is what this key was sent.
    unpark(w.pool(), run, approval).await;
    set_status(w.pool(), run, "completed").await;
    let rest = until_closed(&mut other).await;
    let names: Vec<_> = rest.iter().map(|f| f.name.as_str()).collect();
    assert!(
        names.iter().all(|n| *n == "run.updated"),
        "only snapshot and run.updated reach a key that did not start the run: {names:?}"
    );
    for f in &rest {
        let text = f.data.to_string();
        for m in [
            MARKER,
            "TOOL-MARK-5521",
            "RATIONALE-MARK-5521",
            "REASON-MARK-5521",
        ] {
            assert!(!text.contains(m), "{m} reached the key: {text}");
        }
    }
    // The route stays a 404 for it.
    assert_eq!(
        w.get(&w.other.1, &format!("/v1/agent-runs/{run}/approval"))
            .await
            .0,
        404
    );
}

/// A world whose keepalive never fires in a test, so only the check before an approval frame can end a stream.
async fn world_slow_keepalive() -> World {
    let aw = world_with(None, vec![], |s| {
        s.with_agent_run_api_enabled(true)
            .with_run_event_poll(Duration::from_millis(40))
            .with_approval_keepalive(Duration::from_secs(3600))
    })
    .await;
    let starter = mint(&aw, json!({"name": "starter"})).await;
    World {
        aw,
        other: starter.clone(),
        approver: starter.clone(),
        scoped: starter.clone(),
        starter,
    }
}

#[tokio::test]
async fn a_revoked_key_is_sent_no_arguments_and_its_stream_ends_with_session_expired() {
    let w = world_slow_keepalive().await;
    let run = insert_run(
        w.pool(),
        "alice",
        RunKind::Agent,
        Some((w.starter.0, "starter")),
    )
    .await;
    let mut sse = w
        .open(&w.starter.1, &format!("/v1/agent-runs/{run}/events"))
        .await;
    assert_eq!(sse.next().await.name, "snapshot");
    let r =
        w.aw.w
            .http
            .delete(format!(
                "http://{}/v1/api-keys/{}",
                w.aw.w.addr, w.starter.0
            ))
            .bearer_auth(&w.aw.w.token)
            .send()
            .await
            .unwrap();
    assert!(r.status().is_success(), "{}", r.status());
    // Only now does the run park; the keepalive is an hour away, so the check before the approval frame is what notices.
    let approval = park(w.pool(), run, "alice", "mail__send", MARKER).await;
    let rest = until_closed(&mut sse).await;
    let names: Vec<_> = rest.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(
        names.last(),
        Some(&"session_expired"),
        "the stream ends with session_expired: {names:?}"
    );
    assert!(!names.contains(&"approval.created"), "{names:?}");
    assert!(
        rest.iter().all(|f| !f.data.to_string().contains(MARKER)),
        "no arguments reached the dead key"
    );
    assert!(
        rows_for(&w, approval).await.is_empty(),
        "no audit row names the dead key"
    );
}

async fn block_key_argument_audit(w: &World) {
    sqlx::query(
        "CREATE FUNCTION refuse_key_audit() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'refused'; END $$",
    )
    .execute(w.pool())
    .await
    .unwrap();
    sqlx::query("CREATE TRIGGER refuse_key_audit BEFORE INSERT ON authz_audit FOR EACH ROW WHEN (NEW.verb = 'read' AND NEW.via LIKE 'api_key:%' AND NEW.resource LIKE 'approval:%') EXECUTE FUNCTION refuse_key_audit()")
        .execute(w.pool())
        .await
        .unwrap();
}

async fn allow_key_argument_audit(w: &World) {
    sqlx::query("DROP TRIGGER refuse_key_audit ON authz_audit")
        .execute(w.pool())
        .await
        .unwrap();
}

#[tokio::test]
async fn while_the_argument_audit_row_cannot_be_written_no_arguments_are_delivered_and_they_follow_once_it_can(
) {
    let w = world().await;
    block_key_argument_audit(&w).await;
    // Parked before the stream opens: the route and the opening snapshot.
    let (run, _) = w.parked(RunKind::Agent, Some(&w.starter)).await;
    let (status, v) = w
        .get(&w.starter.1, &format!("/v1/agent-runs/{run}/approval"))
        .await;
    assert!(status >= 500, "{status} {v}");
    assert!(!v.to_string().contains(MARKER));
    let mut opened = w
        .open(&w.starter.1, &format!("/v1/agent-runs/{run}/events"))
        .await;
    // Parked after the stream opens: the live `approval.created`.
    let live = insert_run(
        w.pool(),
        "alice",
        RunKind::Agent,
        Some((w.starter.0, "starter")),
    )
    .await;
    let mut during = w
        .open(&w.starter.1, &format!("/v1/agent-runs/{live}/events"))
        .await;
    assert_eq!(during.next().await.name, "snapshot");
    park(w.pool(), live, "alice", "mail__send", MARKER).await;
    // Sentinel: the runs end and the streams close; the frames in between are all there was.
    for (r, sse) in [(run, &mut opened), (live, &mut during)] {
        assert_eq!(
            sse.next().await.name,
            if r == run { "snapshot" } else { "run.updated" }
        );
        set_status(w.pool(), r, "completed").await;
        let rest = until_closed(sse).await;
        for f in &rest {
            assert!(
                f.name != "approval.created" && !f.data.to_string().contains(MARKER),
                "{}: {}",
                f.name,
                f.data
            );
        }
    }
    // Once the row can be written, a stream that is waiting gets the frame (retried at the next poll).
    let (again, approval) = w.parked(RunKind::Agent, Some(&w.starter)).await;
    let mut sse = w
        .open(&w.starter.1, &format!("/v1/agent-runs/{again}/events"))
        .await;
    assert_eq!(sse.next().await.name, "snapshot");
    allow_key_argument_audit(&w).await;
    let (_, created) = until(&mut sse, "approval.created").await;
    assert_eq!(created.data["id"], approval.to_string());
    assert!(created.data["arguments"].to_string().contains(MARKER));
}

#[tokio::test]
async fn an_approval_whose_arguments_cannot_be_read_is_not_announced() {
    // The run still reads as waiting on the approval, but its arguments are no longer readable because the approval expired. This
    // covers the expired path deterministically; the race (the run moving on between the stream's read of the run and of the
    // approval) takes the same branch but is not timed here. No `approval.created` without arguments, and no audit row.
    let w = world().await;
    let (run, approval) = w.parked(RunKind::Agent, Some(&w.starter)).await;
    sqlx::query(
        "UPDATE approval_request SET expires_at = now() - interval '1 second' WHERE id = $1",
    )
    .bind(approval)
    .execute(w.pool())
    .await
    .unwrap();
    let mut sse = w
        .open(&w.starter.1, &format!("/v1/agent-runs/{run}/events"))
        .await;
    assert_eq!(sse.next().await.name, "snapshot");
    // Several polls (40 ms each) look at the run while it still reads as waiting on the expired approval; none may announce it.
    tokio::time::sleep(Duration::from_millis(200)).await;
    set_status(w.pool(), run, "completed").await;
    let rest = until_closed(&mut sse).await;
    let names: Vec<_> = rest.iter().map(|f| f.name.as_str()).collect();
    assert!(!names.contains(&"approval.created"), "{names:?}");
    assert_eq!(names.last(), Some(&"run.updated"), "{names:?}");
    assert!(rows_for(&w, approval).await.is_empty());
}

#[tokio::test]
async fn run_stream_ids_are_a_namespace_of_their_own_and_a_resume_is_a_reset_with_a_reason() {
    let w = world().await;
    let run = insert_run(w.pool(), "alice", RunKind::Agent, None).await;
    let path = format!("/v1/agent-runs/{run}/events");
    let mut fresh = w.open(&w.aw.w.token, &path).await;
    let snap = fresh.next().await;
    let id = snap.id.clone().unwrap();
    assert!(id.starts_with("run-"), "{id}");
    // The approvals stream's epoch is another one: a run stream id is no position there.
    let mut approvals = w.open(&w.aw.w.token, "/v1/approval-events").await;
    let a_snap = approvals.next().await;
    assert!(!a_snap.id.clone().unwrap().starts_with("run-"));
    let mut cross = Sse::open_from(w.aw.w.addr, &w.aw.w.token, "/v1/approval-events", Some(&id))
        .await
        .unwrap();
    let (reset, snapshot) = (cross.next().await, cross.next().await);
    assert_eq!(
        (
            reset.name.as_str(),
            reset.data["reason"].as_str(),
            snapshot.name.as_str()
        ),
        ("reset", Some("restart"), "snapshot")
    );
    // On a run stream: its own earlier id is `expired`, another process's `restart`, an approvals id or a future-looking junk `unknown_id`.
    let epoch = id.rsplit_once('-').unwrap().0.to_string();
    for (last, reason) in [
        (id.clone(), "expired"),
        (format!("{epoch}-99999"), "expired"),
        ("run-0000000000000000-1".to_string(), "restart"),
        (a_snap.id.clone().unwrap(), "unknown_id"),
        ("garbage".to_string(), "unknown_id"),
    ] {
        let mut s = Sse::open_from(w.aw.w.addr, &w.aw.w.token, &path, Some(&last))
            .await
            .unwrap();
        let (reset, snapshot) = (s.next().await, s.next().await);
        assert_eq!(
            (reset.name.as_str(), reset.data["reason"].as_str()),
            ("reset", Some(reason)),
            "{last}"
        );
        assert_eq!(snapshot.name, "snapshot", "{last}");
    }
}

async fn rows_for(w: &World, approval: Uuid) -> Vec<(Uuid, String, String)> {
    sqlx::query_as("SELECT principal, verb, via FROM authz_audit WHERE resource = $1 ORDER BY id")
        .bind(format!("approval:{approval}"))
        .fetch_all(w.pool())
        .await
        .unwrap()
}

#[tokio::test]
async fn the_first_delivery_of_arguments_to_a_key_is_audited_once() {
    let w = world().await;
    let alice = dh::uid(w.pool(), "alice").await;
    let (run, approval) = w.parked(RunKind::Agent, Some(&w.starter)).await;
    let route = format!("/v1/agent-runs/{run}/approval");
    // The owner's session and a redacted stream write nothing.
    assert_eq!(w.get(&w.aw.w.token, &route).await.0, 200);
    let mut redacted = w
        .open(&w.other.1, &format!("/v1/agent-runs/{run}/events"))
        .await;
    redacted.next().await;
    assert_eq!(w.get(&w.other.1, &route).await.0, 404);
    assert!(rows_for(&w, approval).await.is_empty());
    // The starting key reads it twice and follows the stream: one row.
    assert_eq!(w.get(&w.starter.1, &route).await.0, 200);
    assert_eq!(w.get(&w.starter.1, &route).await.0, 200);
    let mut stream = w
        .open(&w.starter.1, &format!("/v1/agent-runs/{run}/events"))
        .await;
    stream.next().await;
    assert!(stream.next().await.data["arguments"]
        .to_string()
        .contains(MARKER));
    let rows = rows_for(&w, approval).await;
    assert_eq!(
        rows,
        vec![(
            alice,
            "read".to_string(),
            format!("api_key:{}", w.starter.0)
        )],
        "{rows:?}"
    );
    // An approvals key of the user is another (key, approval) pair.
    assert_eq!(w.get(&w.approver.1, &route).await.0, 200);
    assert_eq!(rows_for(&w, approval).await.len(), 2);
}

#[tokio::test]
async fn a_plain_key_that_started_the_run_still_cannot_decide() {
    let w = world().await;
    let (_, approval) = w.parked(RunKind::Agent, Some(&w.starter)).await;
    let r =
        w.aw.w
            .http
            .post(format!(
                "http://{}/v1/approvals/{approval}/decision",
                w.aw.w.addr
            ))
            .bearer_auth(&w.starter.1)
            .json(&json!({"decision": "approve", "arguments_sha256": "ef".repeat(32)}))
            .send()
            .await
            .unwrap();
    assert_eq!(r.status(), 403);
    let v: Value = r.json().await.unwrap();
    assert_eq!(v["code"], "approvals_key_required");
    let r =
        w.aw.w
            .http
            .get(format!("http://{}/v1/approvals/{approval}", w.aw.w.addr))
            .bearer_auth(&w.starter.1)
            .send()
            .await
            .unwrap();
    assert_eq!(
        r.status(),
        403,
        "the approvals API itself stays closed to a plain key"
    );
}

#[tokio::test]
async fn the_session_description_announces_run_events() {
    let w = world().await;
    let (status, v) = w.get(&w.aw.w.token, "/v1/session").await;
    assert_eq!(status, 200);
    assert_eq!(v["features"]["run_events"], true, "{v}");
}

#[tokio::test]
async fn every_frame_of_a_run_stream_is_an_object_with_canonical_instants() {
    let w = world().await;
    let (run, _) = w.parked(RunKind::Agent, Some(&w.starter)).await;
    let mut sse = w
        .open(&w.aw.w.token, &format!("/v1/agent-runs/{run}/events"))
        .await;
    let (snap, created) = (sse.next().await, sse.next().await);
    for f in [&snap, &created] {
        assert!(f.data.is_object() && f.id.is_some(), "{}", f.name);
        for key in [
            "created_at",
            "started_at",
            "ended_at",
            "deadline_at",
            "expires_at",
            "decided_at",
        ] {
            if let Some(Value::String(t)) = f.data.get(key) {
                assert!(t.ends_with('Z') && t.len() == 24, "{} {key}: {t}", f.name);
            }
        }
    }
    assert_eq!(snap.data["user"]["username"], "alice");
}

#[tokio::test]
async fn a_tool_scoped_key_that_is_revoked_gets_session_expired_on_a_tool_call_stream() {
    let w = world().await;
    let call = insert_run(
        w.pool(),
        "alice",
        RunKind::ToolCall,
        Some((w.scoped.0, "scoped")),
    )
    .await;
    let mut sse = w
        .open(&w.scoped.1, &format!("/v1/tool-calls/{call}/events"))
        .await;
    assert_eq!(sse.next().await.name, "snapshot");
    let r =
        w.aw.w
            .http
            .delete(format!("http://{}/v1/api-keys/{}", w.aw.w.addr, w.scoped.0))
            .bearer_auth(&w.aw.w.token)
            .send()
            .await
            .unwrap();
    assert!(r.status().is_success());
    let rest = until_closed(&mut sse).await;
    assert_eq!(
        rest.last().map(|f| f.name.as_str()),
        Some("session_expired"),
        "{:?}",
        rest.iter().map(|f| &f.name).collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn run_events_on_b_show_the_approval_arguments_of_a_run_parked_on_a() {
    // Run events read the rows, not a replica's activity buffer: a second coordinator (active, with its own hub) over the same database
    // serves the same stream, arguments included, for the key that started the run (HA R11 task 12).
    let w = world().await;
    let (run, approval) = w.parked(RunKind::Agent, Some(&w.starter)).await;
    let me = Uuid::new_v4();
    let forwarder = kubeclaw_coordinator::forward::Forwarder::new(
        std::sync::Arc::new(kubeclaw_coordinator::forward::PgOwners(w.pool().clone())),
        me,
        Duration::from_secs(2),
    );
    let b = common::spawn_admin_server_tuned(
        w.pool().clone(),
        std::sync::Arc::new(kubeclaw_coordinator::turn::control::TurnControl::default()),
        move |s| {
            s.with_agent_run_api_enabled(true)
                .with_run_event_poll(Duration::from_millis(40))
                .with_approval_keepalive(Duration::from_millis(300))
                .with_forwarder(Some(forwarder))
        },
    )
    .await;
    let path = format!("/v1/agent-runs/{run}/events");
    let mut sse = Sse::open(b, &w.starter.1, &path).await.unwrap();
    let snap = sse.next().await;
    assert_eq!(
        (snap.name.as_str(), snap.data["status"].as_str()),
        ("snapshot", Some("waiting"))
    );
    assert_eq!(snap.data["pending_approval_id"], approval.to_string());
    let created = sse.next().await;
    assert_eq!(created.name, "approval.created");
    assert!(created.data["arguments"].to_string().contains(MARKER));
    // A caller who may not see the run gets the same answer here as on the first coordinator.
    let refused = Sse::open(b, &w.aw.bob_token, &path).await.err().unwrap();
    assert_eq!(refused.0, 404);
}
