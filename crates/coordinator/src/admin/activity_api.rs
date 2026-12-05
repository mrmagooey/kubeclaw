//! The user activity API on the admin listener (docs/specs/2026-11-27-v2-activity.md section 6): `GET /v1/activity/turns`,
//! `GET /v1/activity/turns/:turn_id` and the `GET /v1/activity/events` stream. The credential is a session token (an API key is
//! refused); what a caller sees of an entry is decided per read by `activity::access::level_for`.

use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::{Arc, Mutex};

use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, StatusCode};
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
use super::{authenticated_principal_with_kind, AdminState, Credential};
use crate::activity::access::{level_for, Level, Reader, Viewer};
use crate::activity::event::{project, summary_json};
use crate::activity::{EntryMeta, PublishedItem, Replay, StoredEvent};

/// Event streams open at once in this process.
pub const MAX_STREAMS: usize = 64;
/// Event streams open at once for one principal.
pub const MAX_STREAMS_PER_PRINCIPAL: usize = 4;
/// The most entries one list answers with.
pub(crate) const MAX_LIMIT: u32 = 100;
pub(crate) const DEFAULT_LIMIT: u32 = 50;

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

/// Counts open event streams, in total and per principal.
#[derive(Clone)]
pub struct ActivityStreams {
    inner: Arc<StreamsInner>,
}

struct StreamsInner {
    global_cap: usize,
    per_principal_cap: usize,
    open: Mutex<(usize, HashMap<Uuid, usize>)>,
}

impl Default for ActivityStreams {
    fn default() -> Self {
        Self::with_caps(MAX_STREAMS, MAX_STREAMS_PER_PRINCIPAL)
    }
}

impl ActivityStreams {
    pub fn with_caps(global: usize, per_principal: usize) -> Self {
        Self {
            inner: Arc::new(StreamsInner {
                global_cap: global,
                per_principal_cap: per_principal,
                open: Mutex::new((0, HashMap::new())),
            }),
        }
    }

    /// A permit for one more stream, or `None` at either cap.
    pub(crate) fn acquire(&self, principal: PrincipalId) -> Option<StreamPermit> {
        let mut open = self.inner.open.lock().unwrap_or_else(|e| e.into_inner());
        let mine = open.1.get(&principal.0).copied().unwrap_or(0);
        if open.0 >= self.inner.global_cap || mine >= self.inner.per_principal_cap {
            return None;
        }
        open.0 += 1;
        open.1.insert(principal.0, mine + 1);
        Some(StreamPermit {
            inner: self.inner.clone(),
            principal: principal.0,
        })
    }
}

/// Held by a stream for its whole life; dropping it frees the slot.
pub(crate) struct StreamPermit {
    inner: Arc<StreamsInner>,
    principal: Uuid,
}

impl Drop for StreamPermit {
    fn drop(&mut self) {
        let mut open = self.inner.open.lock().unwrap_or_else(|e| e.into_inner());
        open.0 = open.0.saturating_sub(1);
        if let Some(n) = open.1.get_mut(&self.principal) {
            *n -= 1;
            if *n == 0 {
                open.1.remove(&self.principal);
            }
        }
    }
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

/// Parses the raw query string after the disabled and authentication checks, so those answer first (the codes of `AdminQuery`).
pub(crate) fn parse_query<T: DeserializeOwned>(raw: Option<String>) -> Result<T, AdminError> {
    let invalid = || AdminError::bad_request("invalid_query", "a query parameter is missing or invalid");
    let uri: axum::http::Uri = format!("http://activity/?{}", raw.unwrap_or_default())
        .parse()
        .map_err(|_| invalid())?;
    axum::extract::Query::<T>::try_from_uri(&uri).map(|q| q.0).map_err(|_| invalid())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListQuery {
    limit: Option<u32>,
    conversation: Option<String>,
}

/// `GET /v1/activity/turns`: the caller's visible entries, live first, then newest first.
async fn list_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, credential }: Authed,
    RawQuery(raw): RawQuery,
) -> Result<Json<Value>, AdminError> {
    // Defence in depth: `access::enforce` already ran `pre_auth_gate` for this template before authenticating.
    ensure_enabled(&state)?;
    let (_, reader) = reader_for(&state, principal, credential).await?;
    let q: ListQuery = parse_query(raw)?;
    let limit = q.limit.unwrap_or(DEFAULT_LIMIT);
    if !(1..=MAX_LIMIT).contains(&limit) {
        return Err(AdminError::bad_request("invalid_limit", "limit must be between 1 and 100").with_field("limit"));
    }
    let conversation = match q.conversation.as_deref() {
        None => None,
        Some(c) => Some(Uuid::parse_str(c).map_err(|_| {
            AdminError::bad_request("invalid_conversation", "conversation must be a UUID").with_field("conversation")
        })?),
    };
    let hub = state.turns.activity();
    let items: Vec<Value> = hub
        .visible_summaries(&reader, conversation, None)
        .iter()
        .take(limit as usize)
        .map(summary_json)
        .collect();
    Ok(Json(json!({ "epoch": hub.epoch(), "items": items })))
}

/// The one answer for an unknown entry and an entry the caller cannot see.
fn no_such_turn() -> AdminError {
    AdminError::not_found("no such turn")
}

/// `GET /v1/activity/turns/:turn_id`: the entry's summary and its buffered events at the caller's level, oldest first.
async fn get_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, credential }: Authed,
    Path(turn_id): Path<String>,
) -> Result<Json<Value>, AdminError> {
    // Defence in depth: `access::enforce` already ran `pre_auth_gate` for this template before authenticating.
    ensure_enabled(&state)?;
    let (principal, reader) = reader_for(&state, principal, credential).await?;
    let hub = state.turns.activity();
    let view = hub.turn_view(&reader, &turn_id).ok_or_else(no_such_turn)?;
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
    Ok(Json(body))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EventsQuery {
    turn: Option<String>,
}

fn sse_event(name: &str, data: &Value) -> Event {
    Event::default().event(name).data(data.to_string())
}

fn reset(reason: &str) -> Event {
    sse_event("reset", &json!({ "reason": reason }))
}

/// A stored event as its SSE frame, projected for the reader's level.
fn event_frame(epoch: &str, ev: &StoredEvent, level: Level, is_owner: bool) -> Event {
    Event::default()
        .id(format!("{epoch}-{}", ev.seq))
        .event(ev.body.kind())
        .data(project(ev, epoch, level, is_owner).to_string())
}

/// How a stream starts: replaying buffered events (with the seq the client has now seen up to), or a snapshot (after a `reset` with
/// this reason when the client's `Last-Event-ID` could not be honoured).
pub(crate) enum Start {
    Replay(Vec<(Arc<EntryMeta>, Arc<StoredEvent>)>, u64),
    Snapshot(Option<&'static str>),
}

/// Reads a `Last-Event-ID` (`<epoch>-<seq>`) against the hub: replay iff it has the current epoch and a replayable seq.
pub(crate) fn start_for(
    state: &AdminState,
    headers: &HeaderMap,
    reader: &impl Viewer,
    turn: Option<&str>,
) -> Start {
    let Some(raw) = headers.get("last-event-id") else {
        return Start::Snapshot(None);
    };
    let hub = state.turns.activity();
    let Some((epoch, seq)) = raw.to_str().ok().and_then(|v| v.rsplit_once('-')) else {
        return Start::Snapshot(Some("malformed"));
    };
    if epoch != hub.epoch() {
        return Start::Snapshot(Some("epoch"));
    }
    let Ok(after) = seq.parse::<u64>() else {
        return Start::Snapshot(Some("malformed"));
    };
    match hub.replay_after(reader, after, turn) {
        Replay::Events(events) => {
            let high_water = events.iter().map(|(_, e)| e.seq).max().unwrap_or(0).max(after);
            Start::Replay(events, high_water)
        }
        Replay::TooOld => Start::Snapshot(Some("expired")),
        Replay::Future => Start::Snapshot(Some("malformed")),
    }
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
    (high_water, sse_event("snapshot", &json!({ "epoch": hub.epoch(), "items": items })))
}

/// `GET /v1/activity/events`: a `snapshot` (or, with a usable `Last-Event-ID`, the missed events), then every event of an entry
/// visible to the caller. The credential and the caller's levels are re-checked at every keepalive; the stream ends with
/// `session_expired` when the credential fails.
async fn events_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    Authed { principal, credential }: Authed,
    RawQuery(raw): RawQuery,
) -> Result<Response, AdminError> {
    // Defence in depth: `access::enforce` already ran `pre_auth_gate` for this template before authenticating.
    ensure_enabled(&state)?;
    // Subscribe before reading anything (the reader loads the member set), so nothing published in between is missed.
    let mut rx = state.turns.activity().subscribe();
    let mut roster_rx = state.turns.activity().subscribe_roster();
    let (principal, mut reader) = reader_for(&state, principal, credential).await?;
    let q: EventsQuery = parse_query(raw)?;
    let permit = state.activity_streams.acquire(principal).ok_or_else(|| {
        AdminError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "too_many_streams",
            "too many activity event streams are open",
        )
    })?;
    let turn = q.turn;
    let start = start_for(&state, &headers, &reader, turn.as_deref());
    let keepalive = state.approval_keepalive;
    let stream = async_stream::stream! {
        let _permit = permit;
        let hub = state.turns.activity().clone();
        // Events at or below this seq were replayed, or are reflected in the snapshot just sent.
        let mut high_water;
        match start {
            Start::Replay(events, hw) => {
                high_water = hw;
                for (meta, ev) in events {
                    let Some(level) = level_for(&reader, &meta) else { continue };
                    let owner = reader.is_owner(&meta);
                    if level == Level::Detail && !owner {
                        audit_detail(&state, &meta.turn_id, principal).await;
                    }
                    yield Ok::<_, Infallible>(event_frame(hub.epoch(), &ev, level, owner));
                }
            }
            Start::Snapshot(reason) => {
                if let Some(reason) = reason {
                    yield Ok(reset(reason));
                }
                let (hw, frame) = snapshot_frame(&state, &reader, turn.as_deref()).await;
                high_water = hw;
                yield Ok(frame);
            }
        }
        let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + keepalive, keepalive);
        let mut roster_open = true;
        loop {
            tokio::select! {
                r = roster_rx.recv(), if roster_open => match r {
                    // A lagged receiver missed some conversation ids: reloading the whole set covers any of them.
                    Ok(_) | Err(RecvError::Lagged(_)) => {
                        if reload_members(&state, principal, &mut reader).await {
                            let (hw, frame) = snapshot_frame(&state, &reader, turn.as_deref()).await;
                            high_water = hw;
                            yield Ok(frame);
                        }
                    }
                    Err(RecvError::Closed) => roster_open = false,
                },
                msg = rx.recv() => match msg {
                    Ok(p) => {
                        if turn.as_deref().is_some_and(|t| t != p.meta.turn_id) {
                            continue;
                        }
                        let Some(level) = level_for(&reader, &p.meta) else { continue };
                        match &p.item {
                            PublishedItem::Event(ev) => {
                                if ev.seq <= high_water {
                                    continue;
                                }
                                let owner = reader.is_owner(&p.meta);
                                if level == Level::Detail && !owner {
                                    audit_detail(&state, &p.meta.turn_id, principal).await;
                                }
                                yield Ok(event_frame(hub.epoch(), ev, level, owner));
                            }
                            PublishedItem::Dropped { count } => {
                                yield Ok(sse_event("dropped", &json!({ "turn_id": p.meta.turn_id, "count": count })));
                            }
                            PublishedItem::Evicted => {
                                yield Ok(sse_event("turn.evicted", &json!({ "turn_id": p.meta.turn_id })));
                            }
                        }
                    }
                    Err(RecvError::Lagged(_)) => {
                        yield Ok(reset("lagged"));
                        let (hw, frame) = snapshot_frame(&state, &reader, turn.as_deref()).await;
                        high_water = hw;
                        yield Ok(frame);
                    }
                    Err(RecvError::Closed) => break,
                },
                _ = tick.tick() => {
                    let mut members_changed = false;
                    match self::reader(&state, &headers).await {
                        Ok((_, fresh)) => {
                            members_changed = fresh.members != reader.members;
                            reader = fresh;
                        }
                        // Only a failed authentication ends the stream; a grants or database failure keeps the last reader.
                        Err(e) if matches!(e.status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) => {
                            yield Ok(sse_event("session_expired", &json!({})));
                            break;
                        }
                        Err(e) => {
                            tracing::warn!(code = %e.code, "activity stream credential re-check failed; keeping the previous levels");
                        }
                    }
                    yield Ok(Event::default().comment("keepalive"));
                    if members_changed {
                        let (hw, frame) = snapshot_frame(&state, &reader, turn.as_deref()).await;
                        high_water = hw;
                        yield Ok(frame);
                    }
                }
            }
        }
    };
    Ok(Sse::new(stream).into_response())
}

#[cfg(test)]
mod gate_tests {
    use super::gate;

    #[test]
    fn the_pre_auth_gate_only_ever_refuses_activity_templates_while_the_hub_is_off() {
        for template in ["/admin/users", "/v1/approvals", "/v1/approvals/events", "/v1/activityx", "/healthz"] {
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
