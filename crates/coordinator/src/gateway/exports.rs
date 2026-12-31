//! The capability's export routes (docs/specs/2026-12-30-v2-run-file-export.md 8.7, 8.8): with a file retrieval token
//! (`Authorization: Bearer` or `x-kubeclaw-export-token`) a capability lists, reads and deletes the exports of the one anchor the token
//! names, whose owning capability it is.
//!
//! * `GET /v1/exports`: the anchor's `ready` exports, oldest first, `{items, next_cursor}`.
//! * `GET /v1/exports/:id`: the bytes, verified as they stream (`export::serve`).
//! * `DELETE /v1/exports/:id`: `204`; the row goes to `erasing` and the sweep deletes the object.
//!
//! Every use re-reads the revocation state: the token's `sub` must be the capability's service principal, that principal `active` with
//! a `token_epoch` not above the token's, the capability still registered and its live manifest still declaring `uses.exports`. An id
//! that is not a UUID, of another anchor or capability, `uploading`, `erasing` (for a read) or past its retention is the one
//! `404 unknown export`, its probe audited under `export-probe:<capability>` at most once a minute. A read writes its audit allow row
//! before any byte (no row, no bytes). The token is never logged.

use super::agent_runs_bg::{digits, query_pairs, BAD_CURSOR_TEXT, BAD_QUERY_TEXT};
use super::error::Reason;
use super::permits::{Pool, RoutePermit};
use super::{internal, refuse, GatewayState};
use crate::admin::pagination::{decode_cursor, parse_ts_id, ts_id_key, Page};
use crate::export::serve;
use crate::export::Exports;
use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, Utc};
use kubeclaw_broker::{ExportAnchorClaim, ExportReadClaims};
use kubeclaw_store::run_export::{self, Anchor, ExportRow, ListFilter, Order, READABLE};
use kubeclaw_store::{audit, registry, PrincipalId};
use serde_json::json;
use std::sync::Arc;
use uuid::Uuid;

/// The header a capability may send the token in instead of `Authorization: Bearer`.
pub const EXPORT_TOKEN_HEADER: &str = "x-kubeclaw-export-token";
/// The longest and the default page of the list.
pub const MAX_LIST_LIMIT: u64 = 100;
const BAD_LIMIT_TEXT: &str = "invalid_request_error: limit must be an integer from 1 to 100";
const LIST_KEYS: [&str; 2] = ["limit", "cursor"];

/// The token of the request: `Authorization: Bearer <token>` or `x-kubeclaw-export-token`; both present and different is
/// `conflicting_credentials`, neither is `no_token`.
pub(crate) fn export_token(headers: &HeaderMap) -> Result<String, Reason> {
    let value = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    // The scheme is case-insensitive (RFC 7235), as in the gateway's other bearer parsers; any other scheme is not a retrieval token
    // and fails verification as an invalid token.
    let bearer = value(header::AUTHORIZATION.as_str()).map(|v| match v.split_once(' ') {
        Some((scheme, token)) if scheme.eq_ignore_ascii_case("bearer") => token.trim().to_string(),
        _ => v.to_string(),
    });
    match (bearer, value(EXPORT_TOKEN_HEADER).map(str::to_string)) {
        (Some(a), Some(b)) if a != b => Err(Reason::ConflictingCredentials),
        (Some(a), _) => Ok(a),
        (None, Some(b)) => Ok(b),
        (None, None) => Err(Reason::NoToken),
    }
}

/// An admitted capability: who it is, the anchor its token reads, and the route permit it holds for the request.
struct Reader {
    /// The capability's service principal (the token's `sub`), the principal of every audit row.
    principal: PrincipalId,
    capability: String,
    /// `capability:<name>`.
    via: String,
    anchor: Anchor,
    exports: Arc<Exports>,
    _permit: RoutePermit,
}

impl Reader {
    fn probe_resource(&self) -> String {
        format!("export-probe:{}", self.capability)
    }
}

/// The pre-auth permit, the token, the `Other` route permit keyed by the capability, the revocation state and the registry, in that
/// order. A refusal after a verified token is audited under `export-probe:<capability>`.
async fn admit(state: &GatewayState, headers: &HeaderMap) -> Result<Reader, Reason> {
    let pre_auth = state.take_pre_auth()?;
    let token = export_token(headers)?;
    let claims = state.keyring.verify_export_read(&token).map_err(|e| {
        // Debug-escaped (a `kid` is attacker-influenced); no token material in `e`.
        tracing::warn!(error = ?e, "gateway refused a file retrieval token");
        Reason::BadToken
    })?;
    let via = format!("capability:{}", claims.cap);
    let permit = state.promote(pre_auth, Pool::Other, &via)?;
    let principal = Uuid::parse_str(&claims.sub)
        .map(PrincipalId)
        .map_err(|_| Reason::BadToken)?;
    let resource = format!("export-probe:{}", claims.cap);
    if let Err(reason) = check_holder(state, &claims, principal).await {
        if reason == Reason::Internal {
            return Err(reason);
        }
        return Err(refuse(state, principal, &via, &resource, reason, None).await);
    }
    let Some(exports) = state.exports.clone() else {
        return Err(Reason::UnknownExport);
    };
    let anchor = match claims.anchor {
        ExportAnchorClaim::Task(t) => Anchor::Task(t),
        ExportAnchorClaim::Run(r) => Anchor::Run(r),
    };
    Ok(Reader {
        principal,
        capability: claims.cap,
        via,
        anchor,
        exports,
        _permit: permit,
    })
}

/// The revocation state, read on every use: the capability's service principal exists and is the token's `sub`, is `active`, its epoch
/// is not above the token's, the capability is still registered, and its live manifest still declares `uses.exports` (the opt-in the
/// token was issued under).
async fn check_holder(
    state: &GatewayState,
    claims: &ExportReadClaims,
    principal: PrincipalId,
) -> Result<(), Reason> {
    let own = kubeclaw_store::identity::service_principal_id(&state.pool, &claims.cap)
        .await
        .map_err(internal("export reader service principal lookup failed"))?;
    match own {
        None => return Err(Reason::ViaUnknown),
        Some(id) if id != principal.0 => return Err(Reason::BadToken),
        Some(_) => {}
    }
    let live = kubeclaw_store::task::service_principal_state(&state.pool, &claims.cap)
        .await
        .map_err(internal("export reader service principal read failed"))?;
    match live {
        Some((status, epoch)) if status == "active" && epoch <= claims.epoch => {}
        Some(_) => return Err(Reason::TokenRevoked),
        None => return Err(Reason::ViaUnknown),
    }
    let manifest = registry::get_capability(&state.pool, &claims.cap)
        .await
        .map_err(internal("export reader manifest read failed"))?;
    match manifest {
        None => Err(Reason::ViaUnknown),
        Some(m) if !m.uses.exports => Err(Reason::NotDeclared),
        Some(_) => Ok(()),
    }
}

/// The one `404 unknown export`: its probe audited under the reader's own bucket at most once a minute (the task routes' limiter, keyed
/// `export-probe:<capability>`). A failed audit write fails closed and gives the slot back.
async fn unknown(state: &GatewayState, reader: &Reader) -> Reason {
    let key = reader.probe_resource();
    if !state
        .probe_limiter
        .try_take(&key, std::time::Instant::now())
    {
        return Reason::UnknownExport;
    }
    let r = refuse(
        state,
        reader.principal,
        &reader.via,
        &key,
        Reason::UnknownExport,
        None,
    )
    .await;
    if r == Reason::Internal {
        state.probe_limiter.release(&key);
    }
    r
}

/// Whether a ready row is past its retention (the sweep has not reached it yet).
fn expired(row: &ExportRow, now: DateTime<Utc>) -> bool {
    row.expires_at.is_some_and(|t| t <= now)
}

/// The row of `id` when it is the reader's: its anchor, its capability, and (for a read) `ready` and within retention.
async fn owned(
    state: &GatewayState,
    reader: &Reader,
    id: &str,
) -> Result<Option<ExportRow>, Reason> {
    let Ok(id) = Uuid::parse_str(id) else {
        return Ok(None);
    };
    let row = run_export::get(&state.pool, id, reader.exports.config.retain)
        .await
        .map_err(internal("gateway export lookup failed"))?;
    Ok(row.filter(|r| {
        r.anchor == reader.anchor && r.capability.as_deref() == Some(reader.capability.as_str())
    }))
}

/// One export audit row (`read` or `delete`), detail `{anchor, owner}`; paths never reach the audit.
async fn audit_row(
    state: &GatewayState,
    reader: &Reader,
    verb: &str,
    row: &ExportRow,
) -> Result<(), Reason> {
    let detail = json!({"anchor": row.anchor, "owner": row.principal}).to_string();
    audit::insert_audit_full(
        &state.pool,
        &audit::AuditInsert {
            principal: reader.principal.0,
            verb,
            resource: &format!("export:{}", row.id),
            verdict: "allow",
            reason: &detail,
            via: Some(&reader.via),
            rationale: None,
            agent_run: None,
        },
    )
    .await
    .map_err(|e| {
        tracing::error!(error = ?e, export = %row.id, "writing an export audit row failed; failing closed");
        Reason::Internal
    })
}

pub(crate) async fn list_handler(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    match list(&state, &headers, &uri).await {
        Ok(resp) => resp,
        Err(reason) => reason.into_response(),
    }
}

/// The keyset position a list continues after.
type After = Option<(DateTime<Utc>, Uuid)>;

/// `limit` (1..=100, default 100) and `cursor`; first fault wins in that order.
fn parse_list_query(uri: &Uri) -> Result<(i64, After), Reason> {
    let pairs = query_pairs(uri, &LIST_KEYS).ok_or(Reason::InvalidRequest(BAD_QUERY_TEXT))?;
    let value = |name: &str| {
        pairs
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    };
    let limit = match value("limit") {
        None => MAX_LIST_LIMIT as i64,
        Some(l) => digits(l)
            .filter(|n| (1..=MAX_LIST_LIMIT).contains(n))
            .map(|n| n as i64)
            .ok_or(Reason::InvalidRequest(BAD_LIMIT_TEXT))?,
    };
    let after = match value("cursor") {
        None => None,
        Some(c) => {
            let bad = |_| Reason::InvalidRequest(BAD_CURSOR_TEXT);
            parse_ts_id(&Some(decode_cursor(c).map_err(bad)?)).map_err(bad)?
        }
    };
    Ok((limit, after))
}

async fn list(state: &GatewayState, headers: &HeaderMap, uri: &Uri) -> Result<Response, Reason> {
    let reader = admit(state, headers).await?;
    let (limit, after) = parse_list_query(uri)?;
    let filter = ListFilter {
        principal: None,
        anchor: Some(reader.anchor.clone()),
        capability: Some(reader.capability.clone()),
        run: None,
        states: READABLE,
    };
    let rows = run_export::list(
        &state.pool,
        &filter,
        Order::OldestFirst,
        after,
        limit + 1,
        reader.exports.config.retain,
    )
    .await
    .map_err(internal("gateway export list failed"))?;
    let page = Page::from_probe(rows, limit, |r| ts_id_key(r.created_at, r.id));
    let items: Vec<_> = page.items.iter().map(serve::item_json).collect();
    let body = json!({"items": items, "next_cursor": page.next_cursor});
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(body)).into_response())
}

/// `GET` only: axum routes `HEAD` to a `get` handler, and a `HEAD` must neither take a read permit nor write a read audit row, so it is
/// `405` before anything else.
pub(crate) async fn get_handler(
    State(state): State<Arc<GatewayState>>,
    method: Method,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    if method == Method::HEAD {
        return Reason::MethodNotAllowed.into_response();
    }
    match read(&state, &id, &headers).await {
        Ok(resp) => resp,
        Err(reason) => reason.into_response(),
    }
}

/// Resolve (`ready`, within retention), read permit, audit allow row, GetObject, verified stream.
async fn read(state: &GatewayState, id: &str, headers: &HeaderMap) -> Result<Response, Reason> {
    let reader = admit(state, headers).await?;
    let row = owned(state, &reader, id)
        .await?
        .filter(|r| r.state == "ready" && !expired(r, Utc::now()));
    let Some(row) = row else {
        return Err(unknown(state, &reader).await);
    };
    let Some(expected) = serve::Expected::of(&row, "gateway") else {
        tracing::error!(export = %row.id, "a ready export has no digest");
        return Err(Reason::Internal);
    };
    let Some(permit) = reader.exports.try_read(&reader.via) else {
        return Err(Reason::ExportReadBusy);
    };
    audit_row(state, &reader, "read", &row).await?;
    let no_progress = reader.exports.no_progress();
    let body = serve::open(reader.exports.store.as_ref(), &row.object_key, no_progress)
        .await
        .map_err(|e| {
            // The store's error text can carry a response body; the export id and the kind are enough.
            let kind = if matches!(e, crate::export::StoreError::NotFound) {
                "missing"
            } else {
                "failed"
            };
            tracing::error!(export = %row.id, kind, "an export read could not open its object");
            Reason::ExportStorageUnavailable
        })?;
    let mut resp = Response::new(serve::verified(body, expected, no_progress, permit));
    *resp.headers_mut() = serve::headers(&row);
    Ok(resp)
}

pub(crate) async fn delete_handler(
    State(state): State<Arc<GatewayState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    match delete(&state, &id, &headers).await {
        Ok(resp) => resp,
        Err(reason) => reason.into_response(),
    }
}

/// A `ready` row of the reader's within its retention is audited (`delete`, fail closed) and marked `erasing`; one already `erasing` is
/// `204` again; anything else (past retention included, as for a read) is the one `404`.
async fn delete(state: &GatewayState, id: &str, headers: &HeaderMap) -> Result<Response, Reason> {
    let reader = admit(state, headers).await?;
    let Some(row) = owned(state, &reader, id).await? else {
        return Err(unknown(state, &reader).await);
    };
    match row.state.as_str() {
        "ready" if !expired(&row, Utc::now()) => {
            audit_row(state, &reader, "delete", &row).await?;
            // False only when the row went meanwhile (the sweep, an erase): it was the reader's, and it is gone, so `204` too.
            run_export::mark_erasing_owned(&state.pool, row.id, &reader.anchor, &reader.capability)
                .await
                .map_err(internal("gateway export delete failed"))?;
        }
        "erasing" => {}
        _ => return Err(unknown(state, &reader).await),
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn hdrs(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(
                axum::http::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                HeaderValue::from_str(v).unwrap(),
            );
        }
        h
    }

    #[test]
    fn the_token_comes_from_bearer_or_the_export_header() {
        assert_eq!(
            export_token(&hdrs(&[("authorization", "Bearer t1")])),
            Ok("t1".into())
        );
        assert_eq!(
            export_token(&hdrs(&[(EXPORT_TOKEN_HEADER, "t1")])),
            Ok("t1".into())
        );
        assert_eq!(
            export_token(&hdrs(&[
                ("authorization", "Bearer t1"),
                (EXPORT_TOKEN_HEADER, "t1")
            ])),
            Ok("t1".into())
        );
        assert_eq!(
            export_token(&hdrs(&[
                ("authorization", "Bearer t1"),
                (EXPORT_TOKEN_HEADER, "t2")
            ])),
            Err(Reason::ConflictingCredentials)
        );
        assert_eq!(export_token(&hdrs(&[])), Err(Reason::NoToken));
        assert_eq!(
            export_token(&hdrs(&[("x-api-key", "t1")])),
            Err(Reason::NoToken)
        );
        assert_eq!(
            export_token(&hdrs(&[("authorization", "  ")])),
            Err(Reason::NoToken)
        );
    }

    #[test]
    fn the_list_query_is_limit_and_cursor_only() {
        let q = |s: &str| parse_list_query(&format!("/v1/exports?{s}").parse::<Uri>().unwrap());
        assert_eq!(q("").unwrap().0, 100);
        assert_eq!(q("limit=1").unwrap().0, 1);
        assert_eq!(q("limit=100").unwrap().0, 100);
        for bad in [
            "limit=0",
            "limit=101",
            "limit=x",
            "limit=1&limit=2",
            "state=ready",
            "cursor=!!!",
        ] {
            assert!(q(bad).is_err(), "{bad}");
        }
        let when = Utc::now();
        let cursor = crate::admin::pagination::encode_cursor(&ts_id_key(when, Uuid::from_u128(1)));
        assert_eq!(
            q(&format!("cursor={cursor}")).unwrap().1.unwrap().1,
            Uuid::from_u128(1)
        );
    }
}
