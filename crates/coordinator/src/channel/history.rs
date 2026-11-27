//! The `History` rpc: an adapter reads back one of ITS OWN conversations' transcripts (issue #9).
//!
//! Authenticated like `Session` (the per-instance channel credential) plus the instance id in metadata, since a credential is
//! only meaningful for the instance it was minted for. Scope is `(instance, conversation_ref)`, the same key the turn loop
//! stores under, so another instance's conversation cannot even be addressed; it answers NOT_FOUND exactly like a missing one.

// `tonic::Status` is large, same allow as the rest of this module's rpc surface.
#![allow(clippy::result_large_err)]

use kubeclaw_proto::channel::{AttachmentRef, HistoryMessage, HistoryRequest, HistoryResponse};
use kubeclaw_store::conversation::HistoryRow;
use tonic::{Request, Response, Status};

use super::auth;
use super::registry::ConnectionRegistry;

/// Metadata key naming the instance whose credential is presented.
pub const INSTANCE_HEADER: &str = "x-kubeclaw-channel-instance";
pub const DEFAULT_LIMIT: u32 = 50;
pub const MAX_LIMIT: u32 = 200;
/// Prefix of the opaque `before`/`next_before` cursor (the message id behind it).
const CURSOR_PREFIX: &str = "m";

#[allow(clippy::result_large_err)]
fn instance_id<T>(request: &Request<T>) -> Result<String, Status> {
    let v = request
        .metadata()
        .get(INSTANCE_HEADER)
        .ok_or_else(|| Status::unauthenticated("missing x-kubeclaw-channel-instance metadata"))?;
    match v.to_str() {
        Ok(s) if !s.is_empty() => Ok(s.to_string()),
        _ => Err(Status::unauthenticated(
            "x-kubeclaw-channel-instance metadata must be a non-empty string",
        )),
    }
}

fn clamp_limit(requested: u32) -> u32 {
    match requested {
        0 => DEFAULT_LIMIT,
        n => n.min(MAX_LIMIT),
    }
}

fn parse_cursor(before: &str) -> Result<Option<i64>, Status> {
    if before.is_empty() {
        return Ok(None);
    }
    before
        .strip_prefix(CURSOR_PREFIX)
        .and_then(|n| n.parse::<i64>().ok())
        .map(Some)
        .ok_or_else(|| Status::invalid_argument("`before` is not a cursor this service issued"))
}

/// The text a user saw or sent: a plain string, or the `text` blocks of a block array, joined with newlines.
fn text_of(content: &serde_json::Value) -> String {
    match content {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Array(blocks) => blocks
            .iter()
            .filter(|b| b["type"] == "text")
            .filter_map(|b| b["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn attachments_of(content: &serde_json::Value) -> Vec<AttachmentRef> {
    let Some(blocks) = content.as_array() else {
        return vec![];
    };
    blocks
        .iter()
        .filter(|b| b["type"] == "kubeclaw_attachment")
        .filter_map(|b| {
            let sha256 = b["sha256"].as_str()?.to_string();
            Some(AttachmentRef {
                uri: format!("blob:sha256:{sha256}"),
                name: b["name"]
                    .as_str()
                    .and_then(crate::turn::rich::sanitise_attachment_name)
                    .unwrap_or_default(),
                mime: b["mime"].as_str().unwrap_or_default().to_string(),
                size: b["size"].as_u64().unwrap_or_default(),
                sha256,
            })
        })
        .collect()
}

/// Newest-first store rows -> an oldest-first page. Rows with neither text nor attachments carry nothing to show and are dropped.
fn to_response(rows: Vec<HistoryRow>, more: bool) -> HistoryResponse {
    let next_before = match (more, rows.last()) {
        (true, Some(oldest)) => format!("{CURSOR_PREFIX}{}", oldest.id),
        _ => String::new(),
    };
    let messages = rows
        .into_iter()
        .rev()
        .filter_map(|r| {
            let text = text_of(&r.content);
            let attachments = attachments_of(&r.content);
            if text.is_empty() && attachments.is_empty() {
                return None;
            }
            Some(HistoryMessage {
                id: r.id.to_string(),
                text,
                ts: r.ts_ms,
                native_identity: if r.role == "user" {
                    r.native_identity.unwrap_or_default()
                } else {
                    String::new()
                },
                role: r.role,
                attachments,
            })
        })
        .collect();
    HistoryResponse {
        messages,
        next_before,
    }
}

/// The credential + instance check shared by `History` and `DeleteConversation`: returns the VERIFIED instance id.
pub(super) async fn authenticate<T>(
    pool: &sqlx::PgPool,
    request: &Request<T>,
    rpc: &'static str,
) -> Result<String, Status> {
    let credential = auth::require_credential(request)?;
    let instance = instance_id(request)?;
    match auth::verify_channel_credential(pool, &instance, &credential).await {
        Ok(true) => Ok(instance),
        Ok(false) => {
            tracing::warn!(instance_id = ?instance, rpc, "rejecting rpc: credential did not match this channel instance");
            Err(Status::unauthenticated(
                "credential did not match this channel instance",
            ))
        }
        Err(e) => {
            tracing::error!(error = %e, instance_id = ?instance, rpc, "credential verification failed");
            Err(Status::internal("credential verification failed"))
        }
    }
}

/// The reply mode `History` applies: the LEAST exposing effective reply among the instance's live sessions (a request names no
/// session, so a looser replica must not widen it); with none live, `reply_default`. Read per request, not cached. A failed read fails the
/// request (`Internal`), never a default.
fn history_reply(settings: &kubeclaw_store::OutputSettings, sessions: &[kubeclaw_proto::channel::Features]) -> kubeclaw_store::ReplyLevel {
    sessions
        .iter()
        .map(|f| super::output::effective_reply_only(settings, f.reply_mode))
        .min_by_key(|r| r.exposure())
        .unwrap_or(settings.reply_default)
}

pub async fn history(
    pool: &sqlx::PgPool,
    registry: &ConnectionRegistry,
    request: Request<HistoryRequest>,
) -> Result<Response<HistoryResponse>, Status> {
    let instance = authenticate(pool, &request, "History").await?;
    let req = request.into_inner();
    let before = parse_cursor(&req.before)?;
    let limit = clamp_limit(req.limit);
    let settings = match kubeclaw_store::channel_instance_output(pool, &instance).await {
        Ok(v) => v,
        Err(e) => {
            tracing::error!(error = %e, instance_id = ?instance, "History output settings lookup failed");
            return Err(Status::internal("history lookup failed"));
        }
    };
    let reply = history_reply(&settings, &registry.all_features(&instance));
    match kubeclaw_store::conversation::history_page(
        pool,
        &instance,
        &req.conversation_ref,
        before,
        limit,
        reply,
    )
    .await
    {
        Ok(Some((rows, more))) => Ok(Response::new(to_response(rows, more))),
        Ok(None) => Err(Status::not_found("no such conversation")),
        Err(e) => {
            tracing::error!(error = %e, instance_id = ?instance, "History query failed");
            Err(Status::internal("history lookup failed"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn history_attachments_carry_the_stored_name() {
        let content = json!([{"type":"text","text":"hi"},{"type":"kubeclaw_attachment","sha256":"ab","mime":"image/png","size":3,"name":"photo.png"}]);
        let a = attachments_of(&content);
        assert_eq!((a[0].sha256.as_str(), a[0].name.as_str()), ("ab", "photo.png"));
        let no_name = attachments_of(&json!([{"type":"kubeclaw_attachment","sha256":"ab"}]));
        assert_eq!(no_name[0].name, "");
        let hostile = attachments_of(&json!([{"type":"kubeclaw_attachment","sha256":"ab","name":"../../etc/passwd"}]));
        assert_eq!(hostile[0].name, "passwd");
    }

    fn row(id: i64, role: &str, content: serde_json::Value) -> HistoryRow {
        HistoryRow {
            id,
            role: role.to_string(),
            content,
            ts_ms: id * 1000,
            native_identity: Some("alice".to_string()),
        }
    }

    #[test]
    fn limit_defaults_when_zero_and_clamps_at_the_maximum() {
        assert_eq!(clamp_limit(0), 50);
        assert_eq!(clamp_limit(7), 7);
        assert_eq!(clamp_limit(200), 200);
        assert_eq!(clamp_limit(201), 200);
        assert_eq!(clamp_limit(u32::MAX), 200);
    }

    #[test]
    fn cursors_round_trip_and_garbage_is_refused() {
        assert_eq!(parse_cursor("").unwrap(), None);
        assert_eq!(parse_cursor("m42").unwrap(), Some(42));
        for bad in ["42", "mx", "m-", "x42", "m 1"] {
            assert_eq!(
                parse_cursor(bad).unwrap_err().code(),
                tonic::Code::InvalidArgument,
                "{bad}"
            );
        }
    }

    #[test]
    fn text_comes_from_strings_and_text_blocks_only() {
        assert_eq!(text_of(&json!("hi")), "hi");
        let blocks = json!([
            {"type": "text", "text": "a"},
            {"type": "tool_use", "id": "t", "name": "n", "input": {}},
            {"type": "text", "text": "b"}
        ]);
        assert_eq!(text_of(&blocks), "a\nb");
        assert_eq!(text_of(&json!({"x": 1})), "");
    }

    /// Docs/specs/2026-11-27-v2-thinking.md T5: a stored assistant row may lead with signed thinking blocks; History never shows them.
    #[test]
    fn thinking_blocks_are_never_part_of_the_text() {
        let blocks = json!([
            {"type": "thinking", "thinking": "private", "signature": "SIG"},
            {"type": "redacted_thinking", "data": "ENC"},
            {"type": "text", "text": "answer"}
        ]);
        assert_eq!(text_of(&blocks), "answer");
        assert_eq!(text_of(&json!([{"type": "thinking", "thinking": "only", "signature": "S"}])), "");
    }

    #[test]
    fn attachments_are_read_from_reference_blocks() {
        let sha = "a".repeat(64);
        let c = json!([
            {"type": "text", "text": "see"},
            {"type": "kubeclaw_attachment", "sha256": sha, "mime": "image/png", "size": 3}
        ]);
        let a = attachments_of(&c);
        assert_eq!(a.len(), 1);
        assert_eq!(a[0].uri, format!("blob:sha256:{sha}"));
        assert_eq!((a[0].mime.as_str(), a[0].size), ("image/png", 3));
        assert!(attachments_of(&json!("plain")).is_empty());
    }

    #[test]
    fn a_page_is_oldest_first_with_a_cursor_at_its_oldest_only_when_more_remain() {
        let rows = vec![
            row(3, "assistant", json!([{"type": "text", "text": "c"}])),
            row(2, "user", json!("b")),
        ];
        let r = to_response(rows.clone(), true);
        let ids: Vec<_> = r.messages.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["2", "3"]);
        assert_eq!(r.next_before, "m2");
        assert_eq!(to_response(rows, false).next_before, "");
    }

    #[test]
    fn only_user_messages_carry_a_native_identity_and_empty_rows_are_dropped() {
        let rows = vec![
            row(3, "assistant", json!([{"type": "text", "text": "ok"}])),
            row(2, "user", json!("hi")),
            row(1, "user", json!([])),
        ];
        let r = to_response(rows, false);
        assert_eq!(r.messages.len(), 2);
        assert_eq!(r.messages[0].native_identity, "alice");
        assert_eq!(r.messages[1].native_identity, "");
    }
}
