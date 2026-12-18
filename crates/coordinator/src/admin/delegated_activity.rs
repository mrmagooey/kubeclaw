//! Delegated reads of live activity (docs/specs/2026-12-05-v2-delegated-access.md D4, D6, D13): `GET /v1/delegated/activity/turns` (the
//! mirror of the owner's `GET /v1/activity/turns`; the delegate side has no single-turn read) and the `GET /v1/delegated/activity/events`
//! stream, scope `activity`. Strict query; the list answers `{epoch, items, next_cursor}` with `limit` 1..500 (default 100) and a keyset
//! `cursor` over the live-first, newest-first order (a snapshot of a live set: an entry that ends between two pages can repeat or be
//! missed).
//!
//! - Login session only. The reader is a [`DelegatedReader`]: entries OWNED by a target the caller holds an `activity` grant on, always
//!   at `Level::Status` (never detail, whatever the instance allows, and even when the caller is also an operator: here the caller acts as
//!   a delegate). The caller's own entries, roster and operator rights are not consulted. `approval_id` is never projected: a delegate
//!   does not own the entry. Every entry and frame carries the owner's `user` label. Every read is audited before data is returned (O6):
//!   opening a stream is one read.
//! - `?user=<username>` narrows to one target (unknown or not visible: `delegation::user_not_found`).
//! - The stream re-reads the grant before EACH frame it would send and at each keepalive (which also re-checks the session, reloads the
//!   visible owners and sends a fresh `snapshot` when they changed). An owner whose grant is gone is dropped from the reader at once.
//!   Cost (D13, no cache): each published event of a visible owner costs one grant lookup per open stream.
//! - Fail closed: a snapshot is never built from the in-memory reader. After a broadcast lag the reader is rebuilt from the database
//!   first; a failed reload (or a transient session-check error at a keepalive) leaves the stream open with NO visible owner until a
//!   reload succeeds.
//! - Active mode (HA R11): the list merges the local hub with the `turn` rows of the granted users' turns other coordinators run (the
//!   operator list's keyset, `Status` level, no `approval_id`); a per-turn stream (`turn=`) for an entry of a granted user that this hub
//!   does not show is followed to its owner with the caller's own session, and the owner re-reads the grant before each frame. The
//!   unfiltered stream is local to this coordinator's hub (HA-D14). Single mode reads the hub only.
//! - While the activity hub is disabled these routes answer `404 activity_disabled`, after the session check.

#![allow(clippy::result_large_err)]

use std::sync::Arc;

use async_trait::async_trait;
use axum::extract::State;
use axum::http::{HeaderMap, Uri};
use axum::response::sse::{Event, Sse};
use axum::response::{IntoResponse, Response};
use axum::Json;
use kubeclaw_store::access_grant::Scope;
use kubeclaw_store::PrincipalId;
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use super::access::AdminRoutes;
use super::activity_api::{
    ensure_enabled, notice_frame, replay_high_water, start_for, ActivitySource, ActivityStart, Wake,
};
use super::delegated_api::DELEGATED;
use super::delegated_stream::{session_check, Candidates};
use super::error::AdminError;
use super::pagination::Page;
use super::sse::{self, Out, Start, Timing};
use super::strict::{strict_page, StrictPage, StrictQuery};
use super::AdminState;
use crate::activity::access::{DelegatedReader, Level, Viewer};
use crate::activity::event::{project, summary_json};
use crate::activity::{Published, PublishedItem, StoredEvent};
use crate::delegation::{self, ReadSurface, Session};

const SCOPE: Scope = Scope::Activity;

pub(crate) fn routes() -> AdminRoutes {
    AdminRoutes::new().get("/v1/delegated/activity/turns", list_route, DELEGATED)
}

/// The event stream route, merged outside the request timeout.
pub(crate) fn stream_routes() -> AdminRoutes {
    AdminRoutes::new().get("/v1/delegated/activity/events", events_route, DELEGATED)
}

/// The visible targets of the caller and the reader over them.
async fn reader_for(
    state: &AdminState,
    caller: PrincipalId,
    user: Option<&str>,
) -> Result<(DelegatedReader, Candidates), AdminError> {
    let targets = targets_for(state, caller, user).await?;
    Ok(reader_from(caller, &targets))
}

/// The targets `?user=` selects for the scope (the 404 of an unknown or invisible name).
async fn targets_for(
    state: &AdminState,
    caller: PrincipalId,
    user: Option<&str>,
) -> Result<Vec<delegation::Target>, AdminError> {
    Ok(delegation::resolve_user(&state.pool, caller, SCOPE, user)
        .await?
        .into_targets())
}

fn reader_from(
    caller: PrincipalId,
    targets: &[delegation::Target],
) -> (DelegatedReader, Candidates) {
    let labels = Candidates::of(targets);
    (
        DelegatedReader {
            principal: caller,
            owners: labels.owners(),
        },
        labels,
    )
}

fn with_user(mut v: Value, labels: &Candidates, owner: Uuid) -> Value {
    v["user"] = labels.labels.get(&owner).cloned().unwrap_or(Value::Null);
    v
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListQuery {
    user: Option<String>,
    limit: Option<u32>,
    cursor: Option<String>,
    conversation: Option<String>,
}
strict_page!(ListQuery);

/// The keyset position of an entry in the list order (live first, then newest `started_at` first, then `turn_id`): strings that sort in
/// that order.
pub(crate) fn order_key(s: &crate::activity::event::TurnSummary) -> Vec<String> {
    vec![
        u8::from(s.ended).to_string(),
        format!("{:020}", i64::MAX - s.started_at.timestamp_micros().max(0)),
        s.turn_id.clone(),
    ]
}

/// `GET /v1/delegated/activity/turns[?user=&conversation=&limit=&cursor=]`: the visible targets' entries, live first, then newest first.
async fn list_route(
    State(state): State<Arc<AdminState>>,
    Session(caller): Session,
    StrictQuery(q): StrictQuery<ListQuery>,
) -> Result<Json<Value>, AdminError> {
    ensure_enabled(&state)?;
    let page = q.page().resolve()?;
    let conversation = match q.conversation.as_deref() {
        None => None,
        Some(c) => Some(Uuid::parse_str(c).map_err(|_| {
            AdminError::bad_request("invalid_conversation", "conversation must be a UUID")
                .with_field("conversation")
        })?),
    };
    let targets = targets_for(&state, caller, q.user.as_deref()).await?;
    delegation::audit_read(&state.pool, caller, ReadSurface::Activity, &targets).await?;
    let (reader, labels) = reader_from(caller, &targets);
    let hub = state.turns.activity();
    let mut page = page;
    let (all, key) = match state.forwarder {
        // Active mode: the hub's entries and the rows of the turns other coordinators run (the operator list's machinery).
        Some(_) => (
            super::activity_forward::delegated_entries(&state, &reader, conversation, &mut page)
                .await?,
            super::activity_forward::list_order_key as fn(&_) -> Vec<String>,
        ),
        None => (
            hub.visible_summaries(&reader, conversation, None),
            order_key as fn(&_) -> Vec<String>,
        ),
    };
    let page = Page::from_all(all, &page, key);
    let items: Vec<Value> = page
        .items
        .iter()
        .map(|s| with_user(summary_json(s), &labels, s.owner_id))
        .collect();
    Ok(Json(
        json!({ "epoch": hub.epoch(), "items": items, "next_cursor": page.next_cursor }),
    ))
}

// ---------------------------------------------------------------------------------------------------------------------------------
// GET /v1/delegated/activity/events

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EventsQuery {
    user: Option<String>,
    turn: Option<String>,
}

/// One open stream: the reader, the labels, and what the stream has already sent.
struct Feed {
    state: Arc<AdminState>,
    headers: HeaderMap,
    reader: DelegatedReader,
    labels: Candidates,
    user: Option<String>,
    turn: Option<String>,
    high_water: u64,
}

impl Feed {
    /// A stored event as its frame, projected at the status level for a non-owner, with the owner's label.
    fn frame(&self, ev: &StoredEvent, owner: Uuid) -> Event {
        let epoch = self.state.turns.activity().epoch();
        let body = with_user(
            project(ev, epoch, Level::Status, false),
            &self.labels,
            owner,
        );
        sse::data(&sse::event_id(epoch, ev.seq), ev.body.kind(), &body)
    }

    /// The snapshot frame, and the seq it reflects.
    fn snapshot(&mut self) -> Event {
        let hub = self.state.turns.activity();
        let (hw, entries) = hub.snapshot(&self.reader, None, self.turn.as_deref());
        self.high_water = hw;
        let items: Vec<Value> = entries
            .iter()
            .map(|(s, _)| with_user(summary_json(s), &self.labels, s.owner_id))
            .collect();
        sse::snapshot(
            &sse::event_id(hub.epoch(), hw),
            &json!({ "epoch": hub.epoch(), "items": items }),
        )
    }

    /// The frames a stream starts with: replayed events (the CURRENT reader decides what a replay may carry: a revoked grant's owner
    /// is not in it), or a snapshot (after a `reset` naming why).
    fn start(&mut self, start: ActivityStart) -> Vec<Event> {
        match start {
            Start::Replay(events, after) => {
                self.high_water = replay_high_water(&events, after);
                let visible = events
                    .iter()
                    .filter(|(m, _)| self.reader.level_of(m).is_some());
                visible.map(|(m, ev)| self.frame(ev, m.owner.0)).collect()
            }
            Start::Reset(reason) => vec![sse::reset(reason), self.snapshot()],
            Start::Fresh => vec![self.snapshot()],
        }
    }

    /// Whether the grant on `owner` still covers `activity` (read now); an owner that fails is dropped from the reader.
    async fn still_visible(&mut self, owner: Uuid) -> bool {
        let grant = delegation::can(&self.state.pool, self.reader.principal, SCOPE, owner)
            .await
            .ok()
            .flatten();
        if grant.is_none() {
            self.reader.owners.remove(&owner);
            self.labels.labels.remove(&owner);
        }
        grant.is_some()
    }

    async fn on_published(&mut self, p: Arc<Published>) -> Option<Event> {
        if self.turn.as_deref().is_some_and(|t| t != p.meta.turn_id) {
            return None;
        }
        self.reader.level_of(&p.meta)?;
        if !self.still_visible(p.meta.owner.0).await {
            return None;
        }
        match &p.item {
            PublishedItem::Event(ev) if ev.seq > self.high_water => {
                Some(self.frame(ev, p.meta.owner.0))
            }
            PublishedItem::Event(_) => None,
            // See `activity_api::OwnerFeed::frames_for`: a notice at or below the snapshot's position is reflected in it.
            _ => (p.seq > self.high_water)
                .then(|| notice_frame(self.state.turns.activity().epoch(), &p))
                .flatten(),
        }
    }

    /// Installs a freshly loaded reader (`None`: the load failed, so nothing is visible); whether the visible owners changed.
    fn replace(&mut self, fresh: Option<(DelegatedReader, Candidates)>) -> bool {
        let (reader, labels) = fresh.unwrap_or_else(|| {
            let none = DelegatedReader {
                principal: self.reader.principal,
                owners: Default::default(),
            };
            (none, Candidates::default())
        });
        let changed = reader.owners != self.reader.owners;
        (self.reader, self.labels) = (reader, labels);
        changed
    }

    /// Rebuilds the reader from the database. Fails closed: an unknown user or any error leaves the stream with no visible owner.
    async fn reload(&mut self) -> bool {
        let fresh = reader_for(&self.state, self.reader.principal, self.user.as_deref()).await;
        self.replace(fresh.ok())
    }
}

#[async_trait]
impl sse::Feed<Wake> for Feed {
    async fn on_item(&mut self, wake: Wake) -> Out {
        match wake {
            Wake::Published(p) => Out::frames(self.on_published(p).await.into_iter().collect()),
            Wake::Roster => Out::default(),
        }
    }

    /// After a broadcast lag: a snapshot of a reader rebuilt NOW (the in-memory set may hold a revoked grant).
    async fn on_lag(&mut self) -> Out {
        self.reload().await;
        sse::lagged(vec![self.snapshot()])
    }

    /// Keepalive: the session is re-checked (`None` ends the stream) and the visible owners reloaded; a changed set sends a snapshot.
    /// A transient session-check error keeps the stream open with no visible owner until a reload succeeds.
    async fn on_keepalive(&mut self) -> Option<Out> {
        let changed = match session_check(&self.state, &self.headers).await {
            Ok(_) => self.reload().await,
            Err(e) if matches!(e.status.as_u16(), 401 | 403) => return None,
            Err(_) => self.replace(None),
        };
        Some(if changed {
            Out::one(self.snapshot())
        } else {
            Out::default()
        })
    }
}

/// `GET /v1/delegated/activity/events[?user=&turn=]`: a `snapshot` (or, with a usable `Last-Event-ID`, the missed events), then every
/// event of an entry owned by a visible target, at the status level. The protocol is `admin::sse`'s; the grant is re-read before each frame.
async fn events_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    uri: Uri,
    Session(caller): Session,
    StrictQuery(q): StrictQuery<EventsQuery>,
) -> Result<Response, AdminError> {
    ensure_enabled(&state)?;
    // Subscribe before reading anything, so nothing published in between is missed.
    let rx = state.turns.activity().subscribe();
    let targets = targets_for(&state, caller, q.user.as_deref()).await?;
    // A refused stream (429) is not a read: the permit comes first and the audit row after it.
    let permit = state
        .activity_streams
        .acquire(caller)
        .ok_or_else(|| sse::too_many_streams("activity"))?;
    let (reader, labels) = reader_from(caller, &targets);
    let mut permit = Some(permit);
    let followed = follow_turn(
        &state,
        &headers,
        &uri,
        &reader,
        q.turn.as_deref(),
        &mut permit,
    );
    if let Some(answer) = followed.await {
        return Ok(answer);
    }
    let permit = permit.expect("the forward kept the permit: it answered nothing");
    // O6: opening the stream is one read; reloads at a keepalive or after a `reset` write nothing.
    delegation::audit_read(&state.pool, caller, ReadSurface::Activity, &targets).await?;
    let start = start_for(&state, &headers, &reader, q.turn.as_deref());
    let mut feed = Feed {
        state: state.clone(),
        headers,
        reader,
        labels,
        user: q.user,
        turn: q.turn,
        high_water: 0,
    };
    let first = feed.start(start);
    let source = ActivitySource {
        rx,
        roster_rx: None,
    };
    Ok(Sse::new(sse::drive(
        source,
        feed,
        first,
        permit,
        Timing::keepalive(state.approval_keepalive),
    ))
    .into_response())
}

/// A per-turn stream of a turn this hub shows the caller nothing of follows the turn on its owner (HA R11 task 12), with the caller's
/// own session: the owner re-reads the grant before each frame, so a revoked grant gets no frame. Not followed in single mode, for a
/// caller with no visible target (nothing to ask the owner for), for a request that was forwarded already, or without `turn` (the
/// unfiltered stream is local, HA-D14), or for an entry that is not a granted user's. The owner audits the read, so a followed stream is
/// not audited here too; when the owner cannot be reached (503) no data is returned and no audit row is written anywhere (O6: a read is
/// audited before data is returned).
async fn follow_turn(
    state: &AdminState,
    headers: &HeaderMap,
    uri: &Uri,
    reader: &DelegatedReader,
    turn: Option<&str>,
    permit: &mut Option<sse::StreamPermit>,
) -> Option<Response> {
    let turn = turn?;
    state.forwarder.as_ref()?;
    if reader.owners.is_empty() {
        return None;
    }
    if !state
        .turns
        .activity()
        .snapshot(reader, None, Some(turn))
        .1
        .is_empty()
    {
        return None;
    }
    // Only an entry of a user the caller holds a grant on is followed: any other id answers as an unknown turn does (here, no forward).
    let owner = kubeclaw_store::coordinator_instance::activity_entry_principal(&state.pool, turn)
        .await
        .ok()
        .flatten()?;
    if !reader.owners.contains(&owner) {
        return None;
    }
    super::activity_forward::forward_detail(state, headers, uri, turn, permit).await
}

/// The declarations of these routes.
pub(crate) fn api() -> Vec<super::openapi::RouteDoc> {
    use super::openapi::doc;
    use super::openapi::schema::*;
    const GATES: &[&str] = &["activity_disabled", "session_required"];
    vec![
        doc(
            "GET",
            "/v1/delegated/activity/turns",
            "The granted users' turns (`activity`): live first, then newest first.",
            "delegated",
        )
        .query("user", string(), "Only this granted user.")
        .query("conversation", uuid(), "Only turns of this conversation.")
        .paged()
        .ok(200, page_with(r("ActivityTurn"), vec![("epoch", string())]))
        .errors(GATES),
        doc(
            "GET",
            "/v1/delegated/activity/events",
            "Server-sent events of the granted users' turns.",
            "delegated",
        )
        .query("user", string(), "Only this granted user.")
        .query("turn", string(), "Only this turn.")
        .header("Last-Event-ID", string(), "Resume after this event id.")
        .sse(
            obj(vec![
                ("epoch", string()),
                ("items", array(r("ActivityTurn"))),
            ]),
            super::activity_api::event_frames(r("DelegatedActivityEvent")),
        )
        .errors(&[
            "activity_disabled",
            "session_required",
            "too_many_streams",
            "owner_unavailable",
            "not_owner",
        ]),
    ]
}
