//! `GET /v1/attachments/:handle` (docs/specs/2026-10-28-v2-attachment-handles.md 4.5, A12-A16): a capability or tool that
//! declares `uses.attachments` downloads, by handle, an attachment of the conversation its delegation acts for.
//! Ordered pipeline: concurrency permit, authentication, session admission (depth, mode, liveness), conversation bound to
//! the token, declared `uses.attachments` (LIVE manifest), quota `attachment_fetch`, handler. No policy grant (A14) and no
//! nested-call budget: the quota bucket is the bound. Every refusal after authentication writes a deny row; the allow row is
//! written BEFORE the bytes are returned, and a failed write serves nothing.
use super::error::Reason;
use super::{admit_session, authenticate, internal, live_uses, GatewayState};
use crate::quota::{self, QuotaDecision, QuotaKind};
use axum::body::Body;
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

async fn deny(state: &GatewayState, principal: PrincipalId, via: &str, resource: &str, reason: Reason) -> Reason {
    match audit::insert_audit(&state.pool, principal.0, "read", resource, "deny", reason.code(), Some(via)).await {
        Ok(()) => reason,
        Err(e) => {
            tracing::error!(error = ?e, "writing an attachment refusal audit row failed; failing closed");
            Reason::Internal
        }
    }
}

async fn run(state: &Arc<GatewayState>, handle: &str, headers: &HeaderMap) -> Result<Response, Reason> {
    let _permit = state.permits.clone().try_acquire_owned().map_err(|_| Reason::ConcurrencyCap)?;
    let claims = authenticate(state, headers)?;
    let resource = format!(
        "attachment:{}:{}:{}",
        audit::scrub_audit_text(claims.channel_instance.as_deref().unwrap_or("-"), 64),
        audit::scrub_audit_text(claims.conversation_ref.as_deref().unwrap_or("-"), 128),
        audit::scrub_audit_text(handle, 64),
    );
    // Steps 4-5: depth, mode, turn/task liveness, principal state (a refusal here is audited by `refuse`).
    let (principal, _channel) = admit_session(state, &claims, &resource, false).await?;
    let via = claims.via.clone();
    let (Some(instance), Some(conversation_ref)) =
        (claims.channel_instance.as_deref(), claims.conversation_ref.as_deref())
    else {
        return Err(deny(state, principal, &via, &resource, Reason::NoConversation).await);
    };
    // Declared check against the LIVE manifest.
    let Some(uses) = live_uses(state, &via).await.map_err(internal("gateway manifest read failed"))? else {
        return Err(deny(state, principal, &via, &resource, Reason::ViaUnknown).await);
    };
    if !uses.attachments {
        return Err(deny(state, principal, &via, &resource, Reason::NotDeclared).await);
    }
    // Quota. `attachment_fetch` charges the principal only; no bucket = unrestricted, except the anonymous principal.
    match quota::check_and_consume(&state.pool, &principal, None, QuotaKind::AttachmentFetch)
        .await
        .map_err(internal("gateway quota check failed"))?
    {
        QuotaDecision::Allow => {}
        QuotaDecision::Exceeded { retry_after_secs } => {
            return Err(deny(state, principal, &via, &resource, Reason::QuotaExceeded { retry_after_secs }).await)
        }
        QuotaDecision::AnonymousDenied => {
            return Err(deny(state, principal, &via, &resource, Reason::AnonymousDenied).await)
        }
    }
    // Handler: resolve inside the delegation's conversation only.
    let conversation = kubeclaw_store::conversation::load_conversation(&state.pool, instance, conversation_ref)
        .await
        .map_err(internal("gateway conversation lookup failed"))?;
    let Some(conversation) = conversation else {
        return Err(deny(state, principal, &via, &resource, Reason::AttachmentNotFound).await);
    };
    match attachment_handle::resolve(&state.pool, conversation, handle).await {
        Ok(row) => {
            audit::insert_audit(
                &state.pool,
                principal.0,
                "read",
                &resource,
                "allow",
                &format!("message_id={}", row.summary.message_id),
                Some(&via),
            )
            .await
            .map_err(|e| {
                tracing::error!(error = ?e, "writing an attachment allow audit row failed; serving nothing");
                Reason::Internal
            })?;
            Ok(success(row))
        }
        Err(ResolveError::NotFound) => Err(deny(state, principal, &via, &resource, Reason::AttachmentNotFound).await),
        Err(ResolveError::Ambiguous) => Err(deny(state, principal, &via, &resource, Reason::AmbiguousHandle).await),
        Err(ResolveError::Db(e)) => {
            tracing::error!(error = ?e, "gateway attachment lookup failed");
            Err(Reason::Internal)
        }
    }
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

fn success(row: AttachmentRow) -> Response {
    let mime = HeaderValue::from_str(&row.summary.mime)
        .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream"));
    let len = row.bytes.len();
    let name = row.summary.name.as_deref().and_then(crate::turn::rich::sanitise_attachment_name);
    let mut resp = Response::new(Body::from(row.bytes));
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
        let resp = success(row.clone());
        let h = resp.headers();
        assert_eq!(h["content-type"], "application/pdf");
        assert_eq!(h["content-length"], "3");
        assert_eq!(h["x-kubeclaw-attachment-name"], "UTF-8''my%20report.pdf");
        assert_eq!(h["cache-control"], "no-store");
        assert_eq!(h["x-content-type-options"], "nosniff");
        // No stored name: no name header (never an empty one).
        let mut anon = row;
        anon.summary.name = None;
        assert!(success(anon).headers().get("x-kubeclaw-attachment-name").is_none());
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
        let resp = success(row("text/plain\r\nX-Evil: 1"));
        assert_eq!(resp.headers()["content-type"], "application/octet-stream");
        assert!(resp.headers().get("x-evil").is_none(), "{:?}", resp.headers());
        // Control: a clean mime is passed through, so the probe above can see a served mime.
        assert_eq!(success(row("text/plain")).headers()["content-type"], "text/plain");
    }
}
