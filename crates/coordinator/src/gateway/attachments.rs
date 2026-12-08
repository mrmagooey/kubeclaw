//! `GET /v1/attachments/:handle` (docs/specs/2026-10-28-v2-attachment-handles.md 4.5, A12-A16): a capability or tool that
//! declares `uses.attachments` downloads, by handle, an attachment of the conversation its delegation acts for.
//! Ordered pipeline: concurrency permit, authentication, session admission (depth, mode, liveness), conversation bound to
//! the token, declared `uses.attachments` (LIVE manifest), quota `attachment_fetch`, handler. No policy grant (A14) and no
//! nested-call budget: the quota bucket is the bound. Every refusal after authentication writes a deny row; the allow row is
//! written BEFORE the bytes are returned, and a failed write serves nothing.
use super::error::Reason;
use super::permits::Pool;
use super::{admit_session, authenticate, internal, live_uses, run_of, GatewayState};
use crate::quota::{self, QuotaDecision, QuotaKind};
use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use kubeclaw_store::attachment_handle::{self, AttachmentRow, ResolveError};
use kubeclaw_store::audit;
use kubeclaw_store::PrincipalId;
use std::sync::Arc;

pub(crate) async fn handler(
    State(state): State<Arc<GatewayState>>,
    Path(handle): Path<String>,
    headers: HeaderMap,
) -> Response {
    match run(&state, &handle, &headers).await {
        Ok(resp) => resp,
        Err(reason) => reason.into_response(),
    }
}

/// One attachment-route audit row (`read`), carrying the subagent run of a Turn-mode token (lineage only).
async fn audit_read(
    state: &GatewayState,
    principal: PrincipalId,
    resource: &str,
    verdict: &str,
    reason: &str,
    via: &str,
    agent_run: Option<uuid::Uuid>,
) -> anyhow::Result<()> {
    audit::insert_audit_full(
        &state.pool,
        &audit::AuditInsert { principal: principal.0, verb: "read", resource, verdict, reason, via: Some(via), rationale: None, agent_run },
    )
    .await
}

async fn deny(
    state: &GatewayState,
    principal: PrincipalId,
    via: &str,
    resource: &str,
    reason: Reason,
    agent_run: Option<uuid::Uuid>,
) -> Reason {
    match audit_read(state, principal, resource, "deny", reason.code(), via, agent_run).await {
        Ok(()) => reason,
        Err(e) => {
            tracing::error!(error = ?e, "writing an attachment refusal audit row failed; failing closed");
            Reason::Internal
        }
    }
}

async fn run(state: &Arc<GatewayState>, handle: &str, headers: &HeaderMap) -> Result<Response, Reason> {
    let pre_auth = state.take_pre_auth()?;
    let claims = authenticate(state, headers)?;
    let _permit = state.take_route(Pool::Other, &claims)?;
    drop(pre_auth);
    let resource = format!(
        "attachment:{}:{}:{}",
        audit::scrub_audit_text(claims.channel_instance.as_deref().unwrap_or("-"), 64),
        audit::scrub_audit_text(claims.conversation_ref.as_deref().unwrap_or("-"), 128),
        audit::scrub_audit_text(handle, 64),
    );
    // Steps 4-5: depth, mode, turn/task liveness, and the delegated user's status (C9-2: `admit_session` refuses a disabled user).
    // The attachment still needs its own declared-use, quota and conversation checks below. A refusal here is audited by `refuse`.
    let (principal, _channel) = admit_session(state, &claims, &resource, false).await?;
    let via = claims.via.clone();
    let run = run_of(&claims);
    let (Some(instance), Some(conversation_ref)) =
        (claims.channel_instance.as_deref(), claims.conversation_ref.as_deref())
    else {
        return Err(deny(state, principal, &via, &resource, Reason::NoConversation, run).await);
    };
    // Declared check against the LIVE manifest.
    let Some(uses) = live_uses(state, &via).await.map_err(internal("gateway manifest read failed"))? else {
        return Err(deny(state, principal, &via, &resource, Reason::ViaUnknown, run).await);
    };
    if !uses.attachments {
        return Err(deny(state, principal, &via, &resource, Reason::NotDeclared, run).await);
    }
    // Quota. `attachment_fetch` charges the principal only; no bucket = unrestricted, except the anonymous principal.
    match quota::check_and_consume(&state.pool, &principal, None, QuotaKind::AttachmentFetch)
        .await
        .map_err(internal("gateway quota check failed"))?
    {
        QuotaDecision::Allow => {}
        QuotaDecision::Exceeded { retry_after_secs } => {
            return Err(deny(state, principal, &via, &resource, Reason::QuotaExceeded { retry_after_secs }, run).await)
        }
        QuotaDecision::AnonymousDenied => {
            return Err(deny(state, principal, &via, &resource, Reason::AnonymousDenied, run).await)
        }
    }
    // Handler: resolve inside the delegation's conversation only.
    let conversation = kubeclaw_store::conversation::load_conversation(&state.pool, instance, conversation_ref)
        .await
        .map_err(internal("gateway conversation lookup failed"))?;
    let Some(conversation) = conversation else {
        return Err(deny(state, principal, &via, &resource, Reason::AttachmentNotFound, run).await);
    };
    // Size first (the `bytea` is not read), so a refused large read never loads the blob.
    match attachment_handle::resolve_summary(&state.pool, conversation, handle).await {
        Ok(summary) => {
            let large_permit = match large_permit(state, summary.size) {
                Ok(p) => p,
                Err(()) => return refuse_large(state, principal, &via, &resource, run).await,
            };
            let row = match attachment_handle::resolve(&state.pool, conversation, handle).await {
                Ok(row) => row,
                // Erased between the two statements.
                Err(ResolveError::NotFound) => return Err(deny(state, principal, &via, &resource, Reason::AttachmentNotFound, run).await),
                Err(ResolveError::Ambiguous) => return Err(deny(state, principal, &via, &resource, Reason::AmbiguousHandle, run).await),
                Err(ResolveError::Db(e)) => {
                    tracing::error!(error = ?e, "gateway attachment lookup failed");
                    return Err(Reason::Internal);
                }
            };
            audit_read(state, principal, &resource, "allow", &format!("message_id={}", row.summary.message_id), &via, run)
                .await
            .map_err(|e| {
                tracing::error!(error = ?e, "writing an attachment allow audit row failed; serving nothing");
                Reason::Internal
            })?;
            Ok(success(row, large_permit))
        }
        Err(ResolveError::NotFound) => {
            // C17: nothing is bound yet, but a TURN-mode token may name an attachment of its OWN turn's not-yet-persisted message.
            match serve_pending(state, &claims, conversation, handle, principal, &via, &resource).await? {
                Some(resp) => Ok(resp),
                None => Err(deny(state, principal, &via, &resource, Reason::AttachmentNotFound, run).await),
            }
        }
        Err(ResolveError::Ambiguous) => Err(deny(state, principal, &via, &resource, Reason::AmbiguousHandle, run).await),
        Err(ResolveError::Db(e)) => {
            tracing::error!(error = ?e, "gateway attachment lookup failed");
            Err(Reason::Internal)
        }
    }
}

/// A read permit for a blob above the inline cap (`Ok(None)`: small, no permit; `Err`: all `MAX_LARGE_READS` are taken, never queued).
fn large_permit(state: &GatewayState, size: i64) -> Result<Option<tokio::sync::OwnedSemaphorePermit>, ()> {
    if size <= crate::blob::MAX_ATTACHMENT_BYTES as i64 {
        return Ok(None);
    }
    state.large_reads.clone().try_acquire_owned().map(Some).map_err(|_| ())
}

/// The over-cap answer: a deny row (`large_download_cap`; a failed write fails closed) and a 503, like the blob server's.
async fn refuse_large(
    state: &GatewayState,
    principal: PrincipalId,
    via: &str,
    resource: &str,
    agent_run: Option<uuid::Uuid>,
) -> Result<Response, Reason> {
    audit_read(state, principal, resource, "deny", "large_download_cap", via, agent_run)
        .await
        .map_err(|e| {
            tracing::error!(error = ?e, "writing an attachment refusal audit row failed; failing closed");
            Reason::Internal
        })?;
    Ok((StatusCode::SERVICE_UNAVAILABLE, "too many concurrent large downloads").into_response())
}

/// RFC 5987 `value-chars`: attr-chars stay, every other byte of the UTF-8 name is `%XX`.
pub(crate) fn rfc5987_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"!#$&+-.^_`|~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// C17. `None` = not a pending handle (the caller answers the usual 404). Only a turn-mode token with a `turn_id` consults the registry,
/// keyed by that turn AND the conversation the token resolved to (`admit_session` already proved the turn is live). Every other step of
/// the pipeline (declared uses, quota, deny rows) has run before this; the allow row is written BEFORE the bytes and a failed write serves
/// nothing, exactly as for a bound fetch. The row says `message_id=pending`: the sending message does not exist yet.
async fn serve_pending(
    state: &GatewayState,
    claims: &kubeclaw_broker::DelegationClaims,
    conversation: kubeclaw_store::conversation::ConversationId,
    handle: &str,
    principal: PrincipalId,
    via: &str,
    resource: &str,
) -> Result<Option<Response>, Reason> {
    if !matches!(claims.mode, kubeclaw_broker::DelegationMode::Turn) {
        return Ok(None);
    }
    let Some(turn_id) = claims.turn_id.as_deref() else {
        return Ok(None);
    };
    let item = match state.pending_attachments.lookup(turn_id, conversation, handle) {
        Ok(item) => item,
        Err(ResolveError::NotFound) => return Ok(None),
        Err(ResolveError::Ambiguous) => {
            return Err(deny(state, principal, via, resource, Reason::AmbiguousHandle, run_of(claims)).await)
        }
        Err(ResolveError::Db(e)) => {
            tracing::error!(error = ?e, "pending attachment lookup failed");
            return Err(Reason::Internal);
        }
    };
    let size = match kubeclaw_store::attachment::fetch_owned_blob(&state.pool, &item.channel_instance_id, &item.sha256).await {
        Ok(Some(b)) => b.size,
        Ok(None) => return Ok(None), // swept in the meantime: indistinguishable from not found
        Err(e) => {
            tracing::error!(error = ?e, "pending attachment lookup failed");
            return Err(Reason::Internal);
        }
    };
    let large_permit = match large_permit(state, size) {
        Ok(p) => p,
        Err(()) => return refuse_large(state, principal, via, resource, run_of(claims)).await.map(Some),
    };
    let bytes = match kubeclaw_store::attachment::fetch_blob_bytes(&state.pool, &item.channel_instance_id, &item.sha256).await {
        Ok(Some(b)) => b,
        Ok(None) => return Ok(None), // swept in the meantime: indistinguishable from not found
        Err(e) => {
            tracing::error!(error = ?e, "pending attachment read failed");
            return Err(Reason::Internal);
        }
    };
    audit_read(state, principal, resource, "allow", "message_id=pending", via, run_of(claims))
        .await
        .map_err(|e| {
            tracing::error!(error = ?e, "writing an attachment allow audit row failed; serving nothing");
            Reason::Internal
        })?;
    Ok(Some(success_parts(&item.mime, item.name.as_deref(), bytes, large_permit)))
}

fn success(row: AttachmentRow, permit: Option<tokio::sync::OwnedSemaphorePermit>) -> Response {
    success_parts(&row.summary.mime, row.summary.name.as_deref(), row.bytes, permit)
}

/// The one place the download headers are set: Content-Type (else octet-stream), Content-Length, no-store, nosniff, and the RFC 5987 name
/// only when a sanitised name exists. A bound fetch and a pending fetch both go through it.
fn success_parts(mime: &str, name: Option<&str>, bytes: Vec<u8>, permit: Option<tokio::sync::OwnedSemaphorePermit>) -> Response {
    let mime = HeaderValue::from_str(mime).unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream"));
    let len = bytes.len();
    let name = name.and_then(crate::turn::rich::sanitise_attachment_name);
    let mut resp = Response::new(crate::blob::body_holding(bytes, permit));
    *resp.status_mut() = StatusCode::OK;
    let h = resp.headers_mut();
    h.insert(header::CONTENT_TYPE, mime);
    h.insert(header::CONTENT_LENGTH, HeaderValue::from(len));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(HeaderName::from_static("x-content-type-options"), HeaderValue::from_static("nosniff"));
    if let Some(n) = name {
        // The Err arm is unreachable in practice (the encoder emits only ASCII attr-chars and `%XX`); if it ever fired the
        // download would simply carry no name header, never a malformed one.
        if let Ok(v) = HeaderValue::from_str(&format!("UTF-8''{}", rfc5987_encode(&n))) {
            h.insert(HeaderName::from_static("x-kubeclaw-attachment-name"), v);
        }
    }
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc5987_encoding_keeps_attr_chars_and_percent_encodes_everything_else_as_utf8() {
        assert_eq!(rfc5987_encode("ok-1_2.pdf"), "ok-1_2.pdf");
        assert_eq!(rfc5987_encode("report final.pdf"), "report%20final.pdf");
        assert_eq!(rfc5987_encode("résumé.pdf"), "r%C3%A9sum%C3%A9.pdf");
        assert_eq!(rfc5987_encode("a'b\"c%.png"), "a%27b%22c%25.png");
        assert_eq!(rfc5987_encode("a\r\nb"), "a%0D%0Ab", "no header injection");
    }

    #[test]
    fn the_success_response_carries_exactly_the_documented_headers() {
        use kubeclaw_store::attachment_handle::{AttachmentRow, AttachmentSummary};
        let row = AttachmentRow {
            summary: AttachmentSummary {
                handle: "att_0123456789ab".into(), sha256: "0123456789ab".repeat(5) + "0123", channel_instance_id: "c".into(),
                mime: "application/pdf".into(), size: 3, name: Some("my report.pdf".into()), message_id: 7,
                sent_at: chrono::Utc::now(),
            },
            bytes: b"abc".to_vec(),
        };
        let resp = success(row.clone(), None);
        let h = resp.headers();
        assert_eq!(h["content-type"], "application/pdf");
        assert_eq!(h["content-length"], "3");
        assert_eq!(h["x-kubeclaw-attachment-name"], "UTF-8''my%20report.pdf");
        assert_eq!(h["cache-control"], "no-store");
        assert_eq!(h["x-content-type-options"], "nosniff");
        // No stored name: no name header (never an empty one).
        let mut anon = row;
        anon.summary.name = None;
        assert!(success(anon, None).headers().get("x-kubeclaw-attachment-name").is_none());
    }

    #[test]
    fn a_stored_mime_with_crlf_is_served_as_octet_stream_and_injects_no_header() {
        use kubeclaw_store::attachment_handle::{AttachmentRow, AttachmentSummary};
        let row = |mime: &str| AttachmentRow {
            summary: AttachmentSummary {
                handle: "att_0123456789ab".into(), sha256: "0123456789ab".repeat(5) + "0123", channel_instance_id: "c".into(),
                mime: mime.into(), size: 3, name: Some("a.txt".into()), message_id: 7, sent_at: chrono::Utc::now(),
            },
            bytes: b"abc".to_vec(),
        };
        let resp = success(row("text/plain\r\nX-Evil: 1"), None);
        assert_eq!(resp.headers()["content-type"], "application/octet-stream");
        assert!(resp.headers().get("x-evil").is_none(), "{:?}", resp.headers());
        // Control: a clean mime is passed through, so the probe above can see a served mime.
        assert_eq!(success(row("text/plain"), None).headers()["content-type"], "text/plain");
    }

    #[test]
    fn the_pending_and_bound_responses_set_identical_headers() {
        use kubeclaw_store::attachment_handle::{AttachmentRow, AttachmentSummary};
        let pending = success_parts("application/pdf", Some("my report.pdf"), b"abc".to_vec(), None);
        let bound = success(AttachmentRow {
            summary: AttachmentSummary {
                handle: "att_0123456789ab".into(), sha256: "0123456789ab".repeat(5) + "0123", channel_instance_id: "c".into(),
                mime: "application/pdf".into(), size: 3, name: Some("my report.pdf".into()), message_id: 7, sent_at: chrono::Utc::now(),
            },
            bytes: b"abc".to_vec(),
        }, None);
        assert_eq!(pending.headers(), bound.headers());
        assert!(pending.headers().get("x-kubeclaw-attachment-name").is_some(), "control: a named input does carry the header");
        assert!(success_parts("application/pdf", None, b"abc".to_vec(), None).headers().get("x-kubeclaw-attachment-name").is_none());
    }
}
