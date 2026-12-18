//! The activity routes in active mode (HA R10): a turn's detail and its per-turn event stream live in the buffer of the coordinator
//! that runs the turn, so a request that reaches another coordinator is sent on to the owner. The list needs no forward: it reads the
//! `turn` rows (see `activity_api::list_route`).
//!
//! The caller is authenticated before this module is reached (`reader_for` runs first in every handler), so an unauthenticated or
//! wrong-credential caller never causes an owner lookup or a connect. The request is sent with the caller's own headers (the session
//! or key travels unchanged), so the owner decides what the caller may see: a stranger gets the owner's `404 no such turn`, the same
//! answer as for an unknown turn. The answer streams back unbuffered (`Last-Event-ID` is a header and travels with the request).
//!
//! Note (HA-D24): the forward always speaks plain `http://` to the peer's admin port. That is correct because active mode refuses
//! listener TLS at startup (`replica::refuse_listener_tls`, exit 70); a peer trust design for TLS is a follow-up.
//!
//! The owner of a detail or a stream is [`ActivityOwners`]: the replica running the turn, or the one that ran it while the entry is
//! within the hub's retention (HA R11 Q4), or the one running a background run whose entry id is `agent_run.activity_turn_id`.
//!
//! What is not forwarded, and why:
//! - the unfiltered stream (`/v1/activity/events` without `turn`) shows the entries of this coordinator's own hub only (HA-D14);
//! - a request that carries the forward guard header is never forwarded again: the owner answers from its own hub, or `404`;
//! - an ended turn or a finished run whose owner is stopped, or that ended before the hub's retention, answers `404` (the buffer is gone
//!   with its owner; the list still shows the turn from its row);
//! - the entry of a run that is parked on an approval (`waiting`): parking clears `agent_run.owner_instance` and the row keeps no
//!   record of the parking replica, so a non-owner answers `404` until the run resumes and is owned again (the approval itself is
//!   reached through the approval API and the run events, which read rows, not the buffer; pinned by
//!   `a_parked_runs_entry_on_another_replica_is_404`);
//! - the unfiltered delegated stream (`/v1/delegated/activity/events` without `turn`) is local too; its per-turn form and the delegated
//!   list follow the same rules as the owner's (the list from rows, the stream to the turn's owner with the caller's own session);
//! - run events (`/v1/agent-runs/:id/events`, `/v1/tool-calls/:id/events`) read rows, not a buffer, so every replica serves them
//!   (pinned by `run_events_on_b_show_the_approval_arguments_of_a_run_parked_on_a`).

use axum::body::Body;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use futures::StreamExt;
use kubeclaw_store::turn::{ActivityFilter, ActivityKey, ACTIVITY_ROWS_MAX};
use uuid::Uuid;

use async_trait::async_trait;

use super::error::AdminError;
use super::pagination::{exactly, invalid_cursor, Resolved, MAX_LIMIT};
use super::AdminState;
use crate::activity::access::{DelegatedReader, Reader, Viewer};
use crate::activity::{EntryMeta, TurnSummary};
use crate::forward::{
    addressed_elsewhere, passthrough_headers, record_admin_forwarded, ForwardOutcome, Lookup,
    OwnerKey, OwnerSource, PeerAddr, PeerRequest, Port, FORWARD_HEADER,
};

/// Who owns an activity entry (HA R11 Q4): the replica running the turn; for an ended turn, the replica that ran it while it is alive
/// and the entry is within `retention`; for a background run, the replica that owns the run whose `activity_turn_id` is the entry id.
pub(super) struct ActivityOwners {
    pub(super) pool: sqlx::PgPool,
    pub(super) retention: chrono::Duration,
}

#[async_trait]
impl OwnerSource for ActivityOwners {
    async fn lookup(&self, key: &OwnerKey) -> anyhow::Result<Lookup> {
        use kubeclaw_store::coordinator_instance::{
            lookup_turn_owner, owner_of_activity_run, owner_of_ended_turn, OwnerLookup,
        };
        if let OwnerLookup::Alive(row) = lookup_turn_owner(&self.pool, &key.turn_id).await? {
            return Ok(Lookup::Peer(PeerAddr::from_row(row)?));
        }
        let since = chrono::Utc::now() - self.retention;
        let row = match owner_of_ended_turn(&self.pool, &key.turn_id, since).await? {
            Some(row) => Some(row),
            None => owner_of_activity_run(&self.pool, &key.turn_id).await?,
        };
        Ok(match row {
            Some(row) => Lookup::Peer(PeerAddr::from_row(row)?),
            // Never `Ended` (cacheable for 30 s): an owner that is not alive may be a heartbeat gap that recovers.
            None => Lookup::NoLiveOwner,
        })
    }

    async fn is_alive(&self, instance: Uuid) -> anyhow::Result<bool> {
        Ok(kubeclaw_store::coordinator_instance::is_alive(&self.pool, instance).await?)
    }
}

/// Sends the `GET` for `turn_id` to the coordinator that owns the turn and returns its answer, or `None` when the request is to be
/// answered here: no forwarder (single mode), a request that was forwarded already, a turn with no live owner, or one this coordinator
/// owns (the handler's own `404 no such turn`). `Some` is the owner's answer, or `503 owner_unavailable` when the owner could not be
/// reached after the forwarder's whole retry sequence (a frozen or dead owner never hangs the request). The handler calls this only when
/// its own hub has no entry visible to the caller.
///
/// `held` is what the answer keeps until its body ends or the caller disconnects (a stream permit): it is taken only when `Some` answer
/// streams back, so on `None` the caller still has it.
pub(super) async fn forward_detail<P: Send + 'static>(
    state: &AdminState,
    headers: &HeaderMap,
    uri: &Uri,
    turn_id: &str,
    held: &mut Option<P>,
) -> Option<Response> {
    let forwarder = state.forwarder.as_ref()?;
    if headers.contains_key(FORWARD_HEADER) {
        return None;
    }
    let key = OwnerKey {
        turn_id: turn_id.to_owned(),
        agent_run: None,
    };
    let req = PeerRequest {
        method: Method::GET,
        path_and_query: uri
            .path_and_query()
            .map_or_else(|| uri.path().to_owned(), |p| p.as_str().to_owned()),
        headers: passthrough_headers(headers),
        body: bytes::Bytes::new(),
    };
    let owners = ActivityOwners {
        pool: state.pool.clone(),
        retention: chrono::Duration::from_std(state.turns.activity().retention())
            .unwrap_or(chrono::Duration::days(1)),
    };
    let outcome = match forwarder.forward_via(&owners, &key, Port::Admin, req).await {
        Ok(o) => o,
        Err(e) => {
            tracing::warn!(error = %e, turn_id, "activity forward: owner lookup failed");
            ForwardOutcome::Unavailable
        }
    };
    match outcome {
        ForwardOutcome::Response { response, .. } => {
            record_admin_forwarded("ok");
            Some(
                relay(
                    response.status,
                    response.headers,
                    response.body,
                    held.take(),
                )
                .await,
            )
        }
        ForwardOutcome::Here { .. } => None,
        ForwardOutcome::TurnEnded => {
            record_admin_forwarded("no_owner");
            None
        }
        ForwardOutcome::Unavailable => {
            record_admin_forwarded("unreachable");
            Some(owner_unavailable().into_response())
        }
    }
}

/// 421 `not_owner` for a request to a forwarded activity route (a per-turn detail, which also serves a background run's entry and an
/// ended turn, or the event stream) that names another instance in `x-kubeclaw-forward-to`. The access middleware calls this before it
/// authenticates. `None` in single mode (no forwarder), for every other route and for a call that names this instance or none. Making
/// every template refuse the header would need `not_owner` declared on every route in the OpenAPI document. The forwarded set grew in
/// R11 by one template, the delegated event stream (its per-turn form is forwarded); a background run and an ended turn use the first two.
pub(super) fn wrong_instance(
    state: &AdminState,
    headers: &HeaderMap,
    template: &str,
) -> Option<AdminError> {
    let me = state.forwarder.as_ref()?.me();
    let forwarded = matches!(
        template,
        "/v1/activity/turns/:turn_id" | "/v1/activity/events" | "/v1/delegated/activity/events"
    );
    (forwarded && addressed_elsewhere(headers, me)).then(|| {
        AdminError::new(
            StatusCode::MISDIRECTED_REQUEST,
            "not_owner",
            "this coordinator is not the instance the call names",
        )
    })
}

/// 503 in the admin error envelope: the owner could not be reached; the caller may retry.
fn owner_unavailable() -> AdminError {
    AdminError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "owner_unavailable",
        "the coordinator that runs this turn could not be reached",
    )
}

/// The owner's answer, streamed, with `held` kept until the body ends or the caller disconnects (which drops the upstream request). An
/// error answer is read whole, for at most `ERROR_BODY_MAX` bytes and `ERROR_BODY_WAIT`: a body over the cap, a read error or a stall
/// past the wait leaves an empty body. It is marked as an envelope only when it is JSON with a string `code` (what the owner's admin
/// router wrote); anything else (a proxy's page, a bare status, an empty body) is left unmarked for this router's net to wrap.
async fn relay<P: Send + 'static>(
    status: StatusCode,
    headers: HeaderMap,
    body: Body,
    held: P,
) -> Response {
    const ERROR_BODY_MAX: usize = 64 * 1024;
    const ERROR_BODY_WAIT: std::time::Duration = std::time::Duration::from_secs(5);
    let mut resp = if status.is_client_error() || status.is_server_error() {
        let bytes =
            tokio::time::timeout(ERROR_BODY_WAIT, axum::body::to_bytes(body, ERROR_BODY_MAX))
                .await
                .map(Result::unwrap_or_default)
                .unwrap_or_default();
        let enveloped = serde_json::from_slice::<serde_json::Value>(&bytes)
            .ok()
            .is_some_and(|v| v.get("code").is_some_and(serde_json::Value::is_string));
        let mut resp = Response::new(Body::from(bytes));
        if enveloped {
            resp.extensions_mut().insert(super::envelope::Enveloped);
        }
        resp
    } else {
        let stream =
            futures::stream::unfold((body.into_data_stream(), held), |(mut s, h)| async move {
                s.next().await.map(|item| (item, (s, h)))
            });
        Response::new(Body::from_stream(stream))
    };
    *resp.status_mut() = status;
    *resp.headers_mut() = headers;
    resp
}

/// The row query's limit clamp must leave room for the probe row (`limit + 1`).
const _: () = assert!((MAX_LIMIT as i64) < ACTIVITY_ROWS_MAX);

/// The entries of the active-mode list that can belong to the page `page` asks for: the local hub's summaries and the rows of the turns
/// other coordinators run, read after the cursor (`limit + 1` of them). Rewrites `page.after` to the form [`list_order_key`] compares
/// with. The hub's summaries and the ids the row query leaves out come from one read, so an entry opened in between is in one source or
/// the other.
///
/// Known limit (HA R11, carried to the section 11 list): a page is exact only while every entry sorts at the same place on every
/// replica. The entry the local hub holds is keyed by the hub's own clock (`started_at` and `ended_at` are `Utc::now()` in the process
/// when it opens and ends the entry), every other replica lists the same turn from its row, keyed by the database's times. A list paged
/// through different replicas can therefore repeat or skip an entry whose two keys straddle the cursor. The window is the lag between the
/// row's time and the hub's (milliseconds in practice). Aligning the hub to the row's times (open with the row's start, end with the end
/// `UPDATE`'s `RETURNING ended_at`) touches every end path of a turn and of a run, so it is not done here; pinned by
/// `entries_whose_hub_and_row_times_differ_can_be_skipped_across_replicas`.
pub(super) async fn active_entries(
    state: &AdminState,
    reader: &Reader,
    conversation: Option<Uuid>,
    page: &mut Resolved,
) -> Result<Vec<TurnSummary>, AdminError> {
    let members: Vec<Uuid> = reader.members.iter().copied().collect();
    let filter = if reader.admin {
        ActivityFilter::Operator
    } else {
        ActivityFilter::Reader {
            principal: reader.principal.0,
            members: &members,
        }
    };
    merged_entries(state, reader, filter, conversation, page).await
}

/// [`active_entries`] for a delegate: the entries of the targets the caller holds an `activity` grant on (HA R11 task 12), every one at
/// `Status`.
pub(super) async fn delegated_entries(
    state: &AdminState,
    reader: &DelegatedReader,
    conversation: Option<Uuid>,
    page: &mut Resolved,
) -> Result<Vec<TurnSummary>, AdminError> {
    let owners: Vec<Uuid> = reader.owners.iter().copied().collect();
    let filter = ActivityFilter::Delegate { owners: &owners };
    merged_entries(state, reader, filter, conversation, page).await
}

async fn merged_entries(
    state: &AdminState,
    viewer: &impl Viewer,
    filter: ActivityFilter<'_>,
    conversation: Option<Uuid>,
    page: &mut Resolved,
) -> Result<Vec<TurnSummary>, AdminError> {
    let (mut all, local_ids) = state
        .turns
        .activity()
        .visible_with_ids(viewer, conversation);
    let cursor = activity_cursor(&page.after)?;
    let after = cursor.as_ref().map(|c| &c.0);
    all.extend(
        row_summaries(
            state,
            viewer,
            filter,
            conversation,
            &local_ids,
            after,
            page.limit + 1,
        )
        .await?,
    );
    if let Some((_, canonical)) = cursor {
        page.after = Some(canonical);
    }
    Ok(all)
}

/// The `turn` rows the list shows besides the local hub's entries (HA R10 decision 11): unfinished turns and ended ones within the hub's
/// retention that the local hub does not hold, as summaries without the buffer fields, limited to what `viewer` may see. Every row
/// the reader may see is at `Status` level: detail needs the buffer, which only the owner has. Empty without a forwarder (single mode
/// reads the hub only and issues no query).
///
/// A turn row without a conversation id (admitted, not yet attached to its conversation) is not listed, exactly as the hub has no
/// entry for it before the conversation is known. The store filters by the reader (own turns, roster conversations; everything for an
/// operator) and puts unfinished turns first before its 512-row limit; the list pages past 512 rows by keyset in SQL:
/// `after` is the keyset position of the last row of the previous page and `limit` the number of rows to fetch (the caller asks for one
/// more than its page size).
pub(super) async fn row_summaries(
    state: &AdminState,
    viewer: &impl Viewer,
    filter: ActivityFilter<'_>,
    conversation: Option<Uuid>,
    local_ids: &[String],
    after: Option<&ActivityKey>,
    limit: i64,
) -> Result<Vec<TurnSummary>, AdminError> {
    if state.forwarder.is_none() {
        return Ok(Vec::new());
    }
    let hub = state.turns.activity();
    let retention =
        chrono::Duration::from_std(hub.retention()).unwrap_or(chrono::Duration::days(1));
    let since = chrono::Utc::now() - retention;
    let rows = kubeclaw_store::turn::activity_rows(
        &state.pool,
        since,
        conversation,
        local_ids,
        filter,
        after,
        limit,
    )
    .await
    .map_err(|e| {
        tracing::error!(error = %e, "activity list: reading the turn rows failed");
        AdminError::internal()
    })?;
    Ok(rows
        .iter()
        .filter_map(|row| {
            let meta = EntryMeta::from_row(row)?;
            viewer.level_of(&meta)?;
            Some(TurnSummary::from_row(&meta, row))
        })
        .collect())
}

/// The keyset position of an entry in the active-mode list, the order the store sorts the rows by: unfinished first, then newest first
/// (an ended entry by its end, any other by its start), then turn id. The same three strings as [`super::delegated_activity::order_key`]
/// (so a cursor issued before R11 pages on), with the end time for an ended entry, which is what the SQL keyset compares. The time of a
/// hub entry is the hub's own clock: see the known limit on [`active_entries`].
pub(super) fn list_order_key(s: &TurnSummary) -> Vec<String> {
    let at = match (s.ended, s.ended_at) {
        (true, Some(ended_at)) => ended_at,
        _ => s.started_at,
    };
    vec![
        u8::from(s.ended).to_string(),
        format!("{:020}", i64::MAX - at.timestamp_micros().max(0)),
        descending_id(&s.turn_id),
    ]
}

/// The turn id as it sorts in a list key: the store breaks ties by `id DESC` and the keys sort ascending, so a uuid's hex digits are
/// complemented (`0` <-> `f`, `a` <-> `5`, dashes stay) and written in upper case, which tells it from the plain id of a cursor issued
/// before R11 (always lower case); decoding applies the same map. Any other id (a hub entry may have one) is kept. The discriminator
/// relies on turn ids being v4: the version nibble `4` always flips to `B`, so a flipped id always has an upper-case letter. A future
/// non-v4 id whose flipped form has no letter would be read as a pre-R11 cursor and land off by one on ties only.
fn descending_id(id: &str) -> String {
    match Uuid::parse_str(id) {
        Ok(u) => flip_hex(&u.to_string()).to_ascii_uppercase(),
        Err(_) => id.to_owned(),
    }
}

fn flip_hex(s: &str) -> String {
    s.chars()
        .map(|c| {
            c.to_digit(16)
                .map_or(c, |d| char::from_digit(15 - d, 16).unwrap_or(c))
        })
        .collect()
}

/// The store keyset position of a decoded list cursor (see [`list_order_key`]), and the cursor in the form the entries' keys compare
/// with; `None` without a cursor. A cursor that is not one of this list's is the usual `invalid_cursor`. A cursor issued before R11 holds
/// the plain id (lower case): among the unfinished entries it pages on from that row, and only rows that tie with it to the microsecond may
/// repeat or be skipped. The old key placed an ended entry by its start, the new one by its end, so a cursor in the ended section resumes
/// by end time and may repeat or skip entries (active mode was never released, and single mode keeps the old key).
/// An id that is not a uuid (a hub entry has any id) reads as the greatest uuid: the store then returns a superset of the rows after
/// it, and the merge drops the ones at or before the cursor.
pub(super) fn activity_cursor(
    after: &Option<Vec<String>>,
) -> Result<Option<(ActivityKey, Vec<String>)>, AdminError> {
    // Years 1..=9999 only (see `pagination::parse_ts_id`).
    const MIN_MICROS: i64 = -62_135_596_800_000_000;
    const MAX_MICROS: i64 = 253_402_300_799_999_999;
    let Some(parts) = exactly::<3>(after)? else {
        return Ok(None);
    };
    let [ended, rev, id] = parts;
    let flag = match ended.as_str() {
        "0" => false,
        "1" => true,
        _ => return Err(invalid_cursor()),
    };
    let at = rev
        .parse::<i64>()
        .ok()
        .map(|r| i64::MAX - r)
        .filter(|m| (MIN_MICROS..=MAX_MICROS).contains(m))
        .and_then(chrono::DateTime::from_timestamp_micros)
        .ok_or_else(invalid_cursor)?;
    let plain = if id.chars().any(|c| c.is_ascii_uppercase()) {
        flip_hex(id)
    } else {
        id.clone()
    };
    let turn = Uuid::parse_str(&plain).ok();
    let key = ActivityKey {
        ended: flag,
        at,
        id: turn.unwrap_or(Uuid::max()).to_string(),
    };
    let canonical = vec![
        ended.clone(),
        rev.clone(),
        turn.map_or_else(|| id.clone(), |u| descending_id(&u.to_string())),
    ];
    Ok(Some((key, canonical)))
}
