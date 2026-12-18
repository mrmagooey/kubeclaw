//! The user activity API on the admin listener (docs/specs/2026-11-27-v2-activity.md section 6): `GET /v1/activity/turns`,
//! `GET /v1/activity/turns/:turn_id` and the `GET /v1/activity/events` stream. The credential is a session token (an API key is
//! refused); what a caller sees of an entry is decided per read by `activity::access::level_for`.

use std::sync::Arc;

use axum::extract::{RawQuery, State};
use axum::http::{HeaderMap, StatusCode, Uri};
use async_trait::async_trait;
use axum::response::sse::{Event, Sse};
use axum::response::{IntoResponse, Response};
use axum::Json;
use kubeclaw_policy::Verb;
use kubeclaw_store::PrincipalId;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::broadcast::error::RecvError;
use uuid::Uuid;

use super::access::{Access, AdminRoutes, Authed};
use super::error::AdminError;
use super::sse::{self, Feed, Out, Recv, ReplayErr, Start, Timing};
use super::strict::{AdminPath, NoParams, StrictQuery};
use super::{authenticated_principal_with_kind, AdminState, Credential};
use crate::activity::access::{level_for, Level, Reader, Viewer};
use crate::activity::event::{project, summary_json};
use crate::activity::{EntryMeta, Published, PublishedItem, Replay, StoredEvent};

/// A login session (never an API key); the handlers scope every answer to the caller's own activity.
const ACTIVITY: Access = Access::Authenticated {
    handler_enforced: Some("own activity only"),
};

/// The list and get routes (inside the listener's request timeout).
pub(crate) fn routes() -> AdminRoutes {
    AdminRoutes::new()
        .get("/v1/activity/turns", list_route, ACTIVITY)
        .get("/v1/activity/turns/:turn_id", get_route, ACTIVITY)
}

/// The event stream route, merged outside the request timeout.
pub(crate) fn stream_routes() -> AdminRoutes {
    AdminRoutes::new().get("/v1/activity/events", events_route, ACTIVITY)
}

/// 404 `activity_disabled` while the hub is off, before any authentication.
#[allow(clippy::result_large_err)]
pub(crate) fn ensure_enabled(state: &AdminState) -> Result<(), AdminError> {
    if state.turns.activity().enabled() {
        Ok(())
    } else {
        Err(disabled_error())
    }
}

/// 404 `activity_disabled` for an `/v1/activity` route while the hub is off. The access middleware calls this before it authenticates,
/// so the order is the one the handlers always had: a disabled hub answers 404 to everyone, before any authentication.
pub(crate) fn pre_auth_gate(state: &AdminState, template: &str) -> Option<AdminError> {
    gate(state.turns.activity().enabled(), template)
}

/// [`pre_auth_gate`] without the state: only an `/v1/activity/` route template can be refused, and only while the hub is off.
fn gate(enabled: bool, template: &str) -> Option<AdminError> {
    if !enabled && template.starts_with("/v1/activity/") {
        Some(disabled_error())
    } else {
        None
    }
}

fn disabled_error() -> AdminError {
    AdminError::new(
        StatusCode::NOT_FOUND,
        "activity_disabled",
        "the activity view is disabled",
    )
}

/// Authenticates the caller (a session; never an API key; never the anonymous principal) and loads what a level decision needs:
/// the admin flag (Read on `admin:turns`, no audit) and the roster member set (an error there is an empty set, fail closed).
async fn reader(state: &AdminState, headers: &HeaderMap) -> Result<(PrincipalId, Reader), AdminError> {
    let (principal, credential) = authenticated_principal_with_kind(state, headers).await?;
    reader_for(state, principal, credential).await
}

/// [`reader`] for a caller the access middleware already authenticated.
async fn reader_for(
    state: &AdminState,
    principal: PrincipalId,
    credential: Credential,
) -> Result<(PrincipalId, Reader), AdminError> {
    if matches!(credential, Credential::ApiKey { .. }) {
        return Err(AdminError::forbidden_because(
            "session_required",
            "the activity API needs a login session, not an API key",
        ));
    }
    if principal.0 == kubeclaw_store::ANONYMOUS_PRINCIPAL {
        return Err(AdminError::unauthorized());
    }
    let admin = state
        .policy
        .effective_grants(principal)
        .await
        .map_err(|e| {
            tracing::error!(error = %e, "activity API grant lookup failed");
            AdminError::internal()
        })?
        .allows(Verb::Read, "admin:turns");
    let members = match state.member_source.members_of(principal).await {
        Ok(m) => m,
        Err(e) => {
            tracing::error!(error = %e, "activity API roster lookup failed; the caller has no member access");
            Default::default()
        }
    };
    Ok((principal, Reader { principal, admin, members }))
}

/// Reloads the reader's roster member set from the member source (an error is an empty set, logged as `reader` does). Returns whether
/// the set changed. Never touches the credential: a revoked session still ends only at a keepalive.
async fn reload_members(state: &AdminState, principal: PrincipalId, reader: &mut Reader) -> bool {
    let members = match state.member_source.members_of(principal).await {
        Ok(m) => m,
        Err(e) => {
            tracing::error!(error = %e, "activity API roster lookup failed; the caller has no member access");
            Default::default()
        }
    };
    if members == reader.members {
        return false;
    }
    reader.members = members;
    true
}

/// A non-owner admin first receiving an entry at detail: the hub records it and one `authz_audit` row is written (spec 6.1). A failed
/// write is logged and the read is still served.
async fn audit_detail(state: &AdminState, turn_id: &str, admin: PrincipalId) {
    if !state.turns.activity().first_detail_by(turn_id, admin) {
        return;
    }
    if let Err(e) = kubeclaw_store::audit::insert_audit(
        &state.pool,
        admin.0,
        "read",
        &format!("activity:turn:{turn_id}"),
        "allow",
        "activity detail read",
        Some("admin"),
    )
    .await
    {
        tracing::error!(error = %e, turn_id, "writing the activity detail audit row failed; it is retried at the next delivery");
        // Un-mark the pair, so the next delivery of this entry to this admin writes the row again.
        state.turns.activity().forget_detail_by(turn_id, admin);
    }
}

/// Parses the raw query string after the disabled and authentication checks, so those answer first.
pub(crate) fn parse_query<T: DeserializeOwned>(raw: Option<String>) -> Result<T, AdminError> {
    super::strict::parse_query_str(raw.as_deref())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListQuery {
    limit: Option<u32>,
    cursor: Option<String>,
    conversation: Option<String>,
}
super::strict::strict_page!(ListQuery);

/// `GET /v1/activity/turns[?conversation=&limit=&cursor=]`: the caller's visible entries, live first, then newest first. Pages over a
/// snapshot of the hub (the entries live in memory) with the keyset of [`super::delegated_activity::order_key`]; the `epoch` of the
/// hub sits next to `items` and `next_cursor`.
async fn list_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, credential }: Authed,
    RawQuery(raw): RawQuery,
) -> Result<Json<Value>, AdminError> {
    use super::strict::StrictPage;
    // Defence in depth: `access::enforce` already ran `pre_auth_gate` for this template before authenticating.
    ensure_enabled(&state)?;
    let (_, reader) = reader_for(&state, principal, credential).await?;
    let q: ListQuery = parse_query(raw)?;
    let page = q.page().resolve()?;
    let conversation = match q.conversation.as_deref() {
        None => None,
        Some(c) => Some(Uuid::parse_str(c).map_err(|_| {
            AdminError::bad_request("invalid_conversation", "conversation must be a UUID").with_field("conversation")
        })?),
    };
    let hub = state.turns.activity();
    let all = if state.forwarder.is_some() {
        // Active mode: turns another coordinator runs are listed from their `turn` rows. The hub's summaries and the ids the row query
        // leaves out come from one read, so an entry opened in between is in one source or the other.
        let (mut all, local_ids) = hub.visible_with_ids(&reader, conversation);
        all.extend(super::activity_forward::row_summaries(&state, &reader, conversation, &local_ids).await?);
        all
    } else {
        hub.visible_summaries(&reader, conversation, None)
    };
    let page = super::pagination::Page::from_all(all, &page, super::delegated_activity::order_key);
    let items: Vec<Value> = page.items.iter().map(summary_json).collect();
    Ok(Json(json!({ "epoch": hub.epoch(), "items": items, "next_cursor": page.next_cursor })))
}

/// The one answer for an unknown entry and an entry the caller cannot see.
fn no_such_turn() -> AdminError {
    AdminError::not_found("no such turn")
}

/// `GET /v1/activity/turns/:turn_id`: the entry's summary and its buffered events at the caller's level, oldest first.
async fn get_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    uri: Uri,
    Authed { principal, credential }: Authed,
    AdminPath(turn_id): AdminPath<String>,
    StrictQuery(_): StrictQuery<NoParams>,
) -> Result<Response, AdminError> {
    // Defence in depth: `access::enforce` already ran `pre_auth_gate` for this template before authenticating.
    ensure_enabled(&state)?;
    let (principal, reader) = reader_for(&state, principal, credential).await?;
    let hub = state.turns.activity();
    let Some(view) = hub.turn_view(&reader, &turn_id) else {
        // Not in this hub (or not visible to the caller): in active mode the coordinator that runs the turn answers.
        return match super::activity_forward::forward_detail(&state, &headers, &uri, &turn_id, &mut None::<()>).await {
            Some(answer) => Ok(answer),
            None => Err(no_such_turn()),
        };
    };
    let level = view.summary.level;
    let events: Vec<Value> = view
        .events
        .iter()
        .map(|e| project(e, hub.epoch(), level, view.is_owner))
        .collect();
    let body = json!({
        "epoch": hub.epoch(),
        "turn": summary_json(&view.summary),
        "events": events,
        "dropped": view.dropped,
    });
    if level == Level::Detail && !view.is_owner {
        audit_detail(&state, &turn_id, principal).await;
    }
    Ok(Json(body).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EventsQuery {
    turn: Option<String>,
}

/// A stored event as its data frame, projected for the reader's level.
fn event_frame(epoch: &str, ev: &StoredEvent, level: Level, is_owner: bool) -> Event {
    sse::data(&sse::event_id(epoch, ev.seq), ev.body.kind(), &project(ev, epoch, level, is_owner))
}

/// The frame of a published item that is not a stored event: `turn.dropped` and `turn.evicted` carry the seq of the newest stored event at
/// that moment (they are hints; a replay does not repeat them).
pub(crate) fn notice_frame(epoch: &str, p: &Published) -> Option<Event> {
    let (name, body) = match &p.item {
        PublishedItem::Event(_) => return None,
        PublishedItem::Dropped { count } => ("turn.dropped", json!({ "turn_id": p.meta.turn_id, "count": count })),
        PublishedItem::Evicted => ("turn.evicted", json!({ "turn_id": p.meta.turn_id })),
    };
    Some(sse::data(&sse::event_id(epoch, p.seq), name, &body))
}

/// What the activity hub's broadcasts wake a stream with: a published item, or a roster change (the member set may have changed).
pub(crate) enum Wake {
    Published(Arc<Published>),
    Roster,
}

/// The activity hub's two broadcasts (items and, for the owner stream, roster changes) as one [`sse::Source`].
pub(crate) struct ActivitySource {
    pub rx: tokio::sync::broadcast::Receiver<Arc<Published>>,
    pub roster_rx: Option<tokio::sync::broadcast::Receiver<Uuid>>,
}

#[async_trait]
impl sse::Source for ActivitySource {
    type Item = Wake;

    async fn recv(&mut self) -> Recv<Wake> {
        let roster = async {
            match self.roster_rx.as_mut() {
                Some(r) => r.recv().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            m = self.rx.recv() => match m {
                Ok(p) => Recv::Item(Wake::Published(p)),
                Err(RecvError::Lagged(_)) => Recv::Lagged,
                Err(RecvError::Closed) => Recv::Closed,
            },
            // A lagged roster receiver missed some conversation ids: reloading the whole set covers any of them.
            r = roster => match r {
                Ok(_) | Err(RecvError::Lagged(_)) => Recv::Item(Wake::Roster),
                Err(RecvError::Closed) => { self.roster_rx = None; Recv::Item(Wake::Roster) }
            },
        }
    }
}

/// The reader's start (replayed events, or a reset reason and a snapshot) from `Last-Event-ID`: replay iff it has the current epoch and a
/// replayable seq.
pub(crate) type ActivityStart = Start<Vec<(Arc<EntryMeta>, Arc<StoredEvent>)>>;

pub(crate) fn start_for(state: &AdminState, headers: &HeaderMap, reader: &impl Viewer, turn: Option<&str>) -> ActivityStart {
    let hub = state.turns.activity();
    sse::decide(headers, hub.epoch(), |after| match hub.replay_after(reader, after, turn) {
        Replay::Events(events) => Ok(events),
        Replay::TooOld => Err(ReplayErr::TooOld),
        Replay::Future => Err(ReplayErr::Future),
    })
}

/// The seq a replay reflects: the newest event it carried, never below the id the client sent.
pub(crate) fn replay_high_water(events: &[(Arc<EntryMeta>, Arc<StoredEvent>)], after: u64) -> u64 {
    events.iter().map(|(_, e)| e.seq).max().unwrap_or(0).max(after)
}

/// The `snapshot` frame for the reader and the seq it reflects. Entries first shown at detail to a non-owner admin are audited.
async fn snapshot_frame(state: &AdminState, reader: &Reader, turn: Option<&str>) -> (u64, Event) {
    let hub = state.turns.activity();
    let (high_water, entries) = hub.snapshot(reader, None, turn);
    for (s, owner) in &entries {
        if s.level == Level::Detail && !owner {
            audit_detail(state, &s.turn_id, reader.principal).await;
        }
    }
    let items: Vec<Value> = entries.iter().map(|(s, _)| summary_json(s)).collect();
    let frame = sse::snapshot(&sse::event_id(hub.epoch(), high_water), &json!({ "epoch": hub.epoch(), "items": items }));
    (high_water, frame)
}

struct OwnerFeed {
    state: Arc<AdminState>,
    headers: HeaderMap,
    principal: PrincipalId,
    reader: Reader,
    turn: Option<String>,
    /// Events at or below this seq were replayed, or are reflected in the snapshot just sent.
    high_water: u64,
}

impl OwnerFeed {
    async fn snapshot(&mut self) -> Event {
        let (hw, frame) = snapshot_frame(&self.state, &self.reader, self.turn.as_deref()).await;
        self.high_water = hw;
        frame
    }

    async fn frames_for(&self, p: &Published) -> Option<Event> {
        let hub = self.state.turns.activity();
        if self.turn.as_deref().is_some_and(|t| t != p.meta.turn_id) {
            return None;
        }
        let level = level_for(&self.reader, &p.meta)?;
        match &p.item {
            PublishedItem::Event(ev) => {
                if ev.seq <= self.high_water {
                    return None;
                }
                let owner = self.reader.is_owner(&p.meta);
                if level == Level::Detail && !owner {
                    audit_detail(&self.state, &p.meta.turn_id, self.principal).await;
                }
                Some(event_frame(hub.epoch(), ev, level, owner))
            }
            // `turn.dropped` and `turn.evicted` carry the seq of the newest event when they were published: at or below the snapshot's
            // position they happened before it and its summaries already show them.
            _ => (p.seq > self.high_water).then(|| notice_frame(hub.epoch(), p)).flatten(),
        }
    }
}

#[async_trait]
impl Feed<Wake> for OwnerFeed {
    async fn on_item(&mut self, wake: Wake) -> Out {
        match wake {
            Wake::Roster => {
                if reload_members(&self.state, self.principal, &mut self.reader).await {
                    return Out::one(self.snapshot().await);
                }
                Out::default()
            }
            Wake::Published(p) => Out::frames(self.frames_for(&p).await.into_iter().collect()),
        }
    }

    async fn on_lag(&mut self) -> Out {
        sse::lagged(vec![self.snapshot().await])
    }

    async fn on_keepalive(&mut self) -> Option<Out> {
        let mut members_changed = false;
        match reader(&self.state, &self.headers).await {
            Ok((_, fresh)) => {
                members_changed = fresh.members != self.reader.members;
                self.reader = fresh;
            }
            // Only a failed authentication ends the stream; a grants or database failure keeps the last reader.
            Err(e) if matches!(e.status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) => return None,
            Err(e) => {
                tracing::warn!(code = %e.code, "activity stream credential re-check failed; keeping the previous levels");
            }
        }
        Some(if members_changed { Out::one(self.snapshot().await) } else { Out::default() })
    }
}

/// `GET /v1/activity/events`: a `snapshot` (or, with a usable `Last-Event-ID`, the missed events), then every event of an entry
/// visible to the caller. Ids are `<epoch>-<seq>` of the hub; replay is bounded by each entry's event buffer. The credential and the
/// caller's levels are re-checked at every keepalive; the stream ends with `session_expired` when the credential fails.
async fn events_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    uri: Uri,
    Authed { principal, credential }: Authed,
    RawQuery(raw): RawQuery,
) -> Result<Response, AdminError> {
    // Defence in depth: `access::enforce` already ran `pre_auth_gate` for this template before authenticating.
    ensure_enabled(&state)?;
    // Subscribe before reading anything (the reader loads the member set), so nothing published in between is missed.
    let rx = state.turns.activity().subscribe();
    let roster_rx = state.turns.activity().subscribe_roster();
    let (principal, reader) = reader_for(&state, principal, credential).await?;
    let q: EventsQuery = parse_query(raw)?;
    let mut permit = Some(state.activity_streams.acquire(principal).ok_or_else(|| sse::too_many_streams("activity"))?);
    if let Some(turn) = q.turn.as_deref() {
        // A per-turn stream of a turn this hub does not show the caller follows the turn on its owner (the unfiltered stream never does).
        if state.forwarder.is_some() && state.turns.activity().snapshot(&reader, None, Some(turn)).1.is_empty() {
            if let Some(answer) = super::activity_forward::forward_detail(&state, &headers, &uri, turn, &mut permit).await {
                return Ok(answer);
            }
        }
    }
    let permit = permit.expect("the forward kept the permit: it answered nothing");
    let start = start_for(&state, &headers, &reader, q.turn.as_deref());
    let mut feed = OwnerFeed { state: state.clone(), headers, principal, reader, turn: q.turn, high_water: 0 };
    let first = match start {
        Start::Replay(events, after) => {
            feed.high_water = replay_high_water(&events, after);
            let mut frames = Vec::new();
            for (meta, ev) in events {
                let Some(level) = level_for(&feed.reader, &meta) else { continue };
                let owner = feed.reader.is_owner(&meta);
                if level == Level::Detail && !owner {
                    audit_detail(&state, &meta.turn_id, principal).await;
                }
                frames.push(event_frame(state.turns.activity().epoch(), &ev, level, owner));
            }
            frames
        }
        Start::Reset(reason) => vec![sse::reset(reason), feed.snapshot().await],
        Start::Fresh => vec![feed.snapshot().await],
    };
    let source = ActivitySource { rx, roster_rx: Some(roster_rx) };
    Ok(Sse::new(sse::drive(source, feed, first, permit, Timing::keepalive(state.approval_keepalive))).into_response())
}

/// The declarations of these routes (the caller's own and readable activity).
pub(crate) fn api() -> Vec<super::openapi::RouteDoc> {
    use super::openapi::doc;
    use super::openapi::schema::*;
    const GATES: &[&str] = &["activity_disabled", "session_required"];
    let detail = obj(vec![("epoch", string()), ("turn", r("ActivityTurn")), ("events", array(r("ActivityEvent"))), ("dropped", integer())]);
    vec![
        doc("GET", "/v1/activity/turns", "The turns the caller may see: live first, then newest first.", "activity")
            .query("conversation", uuid(), "Only turns of this conversation.")
            .paged()
            .ok(200, page_with(r("ActivityTurn"), vec![("epoch", string())]))
            .errors(GATES),
        doc("GET", "/v1/activity/turns/:turn_id", "One turn with its retained events.", "activity")
            .ok(200, detail)
            .errors(&["activity_disabled", "session_required", "owner_unavailable", "not_owner"]),
    ]
}

/// The activity stream's frames: one per event kind, plus the notices.
pub(crate) fn event_frames(item: serde_json::Value) -> Vec<(&'static str, serde_json::Value)> {
    use super::openapi::schema::*;
    let kinds = [
        "turn.started", "turn.ended", "model.started", "model.finished", "tool.started", "tool.finished", "approval.created", "approval.resolved",
        "run.started", "run.ended", "task.started", "task.settled",
    ];
    let mut frames: Vec<(&'static str, serde_json::Value)> = kinds.iter().map(|k| (*k, item.clone())).collect();
    frames.push(("turn.dropped", obj(vec![("turn_id", string()), ("count", integer())])));
    frames.push(("turn.evicted", obj(vec![("turn_id", string())])));
    frames
}

/// `GET /v1/activity/events`.
pub(crate) fn stream_api() -> Vec<super::openapi::RouteDoc> {
    use super::openapi::doc;
    use super::openapi::schema::*;
    vec![doc("GET", "/v1/activity/events", "Server-sent events of the turns the caller may see.", "activity")
        .query("turn", string(), "Only this turn.")
        .header("Last-Event-ID", string(), "Resume after this event id.")
        .sse(obj(vec![("epoch", string()), ("items", array(r("ActivityTurn")))]), event_frames(r("ActivityEvent")))
        .errors(&["activity_disabled", "session_required", "too_many_streams", "owner_unavailable", "not_owner"])]
}

#[cfg(test)]
mod gate_tests {
    use super::gate;

    #[test]
    fn the_pre_auth_gate_only_ever_refuses_activity_templates_while_the_hub_is_off() {
        for template in ["/admin/users", "/v1/approvals", "/v1/approval-events", "/v1/activityx", "/healthz"] {
            assert!(gate(false, template).is_none(), "{template} must not consult the activity switch");
        }
        for template in ["/v1/activity/turns", "/v1/activity/turns/:turn_id", "/v1/activity/events"] {
            assert!(gate(true, template).is_none(), "{template}: enabled hub");
            let e = gate(false, template).expect("disabled hub refuses");
            assert_eq!(e.status, axum::http::StatusCode::NOT_FOUND);
        }
    }

    #[test]
    fn every_activity_route_in_the_table_is_covered_by_the_gate_prefix() {
        let activity: Vec<_> = crate::admin::route_table().into_iter().filter(|s| s.path.contains("activity") && !s.path.starts_with("/v1/delegated/")).collect();
        assert_eq!(activity.len(), 3);
        for s in activity {
            assert!(s.path.starts_with("/v1/activity/"), "{}", s.path);
        }
    }
}
