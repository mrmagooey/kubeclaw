//! Spec A7: new caps on what a tool Job's workspace init container may
//! be fed, checked BEFORE any Job is created. Pure and synchronous --
//! no database, no cluster -- so this is unit-testable without either.

use crate::jobs::WorkspaceAttachment;
use crate::workspace_frame::{WORKSPACE_MAX_ATTACHMENTS, WORKSPACE_MAX_BYTES};
use base64::Engine;
use std::collections::HashMap;

/// C16: a large attachment is never loaded, so it has no entry in `resolved`; building a file for it would silently produce an empty one.
pub const LARGE_IN_WORKSPACE_TEXT: &str =
    "a large attachment cannot be placed in the tool workspace; fetch it by handle";

/// Builds the attachment list for a `needs_workspace: true` registry
/// tool call from the turn's already-resolved `owned_blobs`/`resolved`
/// (the SAME two values `attachment_descriptors` already uses, A3 --
/// no second blob-store read). `Err` carries a plain, opaque message
/// the model can relay as-is; it is never a truncation -- either the
/// whole set fits under both caps, or none of it is sent.
pub fn build_workspace_attachments(
    owned: &[kubeclaw_store::attachment::BlobRow],
    resolved: &HashMap<String, String>,
) -> Result<Vec<WorkspaceAttachment>, String> {
    if owned.iter().any(|b| !super::is_inline(b)) {
        return Err(LARGE_IN_WORKSPACE_TEXT.to_string());
    }
    if owned.len() > WORKSPACE_MAX_ATTACHMENTS {
        return Err(format!(
            "attachments exceed the tool workspace limit ({WORKSPACE_MAX_ATTACHMENTS} files)"
        ));
    }
    let mut out = Vec::with_capacity(owned.len());
    let mut total: usize = 0;
    for b in owned {
        let encoded = resolved.get(&b.sha256).cloned().unwrap_or_default();
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .map_err(|_| "attachment payload could not be decoded".to_string())?;
        total += bytes.len();
        if total > WORKSPACE_MAX_BYTES {
            return Err(format!(
                "attachments exceed the tool workspace limit ({WORKSPACE_MAX_BYTES} bytes)"
            ));
        }
        out.push(WorkspaceAttachment {
            sha256: b.sha256.clone(),
            mime: b.mime.clone(),
            bytes,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use kubeclaw_store::attachment::BlobRow;

    fn blob(sha256: &str, mime: &str, size: i64) -> BlobRow {
        BlobRow {
            channel_instance_id: "inst".to_string(),
            sha256: sha256.to_string(),
            mime: mime.to_string(),
            size,
        }
    }

    fn resolved_of(pairs: &[(&str, &[u8])]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(sha, bytes)| {
                (
                    sha.to_string(),
                    base64::engine::general_purpose::STANDARD.encode(bytes),
                )
            })
            .collect()
    }

    #[test]
    fn a_large_attachment_is_refused_not_turned_into_an_empty_file() {
        let owned = vec![blob("aa", "image/png", 3), blob("bb", "application/pdf", crate::blob::MAX_ATTACHMENT_BYTES as i64 + 1)];
        // the large blob is not in `resolved` (it is never loaded)
        let resolved = resolved_of(&[("aa", b"abc")]);
        let err = build_workspace_attachments(&owned, &resolved).unwrap_err();
        assert_eq!(err, "a large attachment cannot be placed in the tool workspace; fetch it by handle");
        assert_eq!(err, LARGE_IN_WORKSPACE_TEXT);
        // control: the small blob alone builds
        assert_eq!(build_workspace_attachments(&owned[..1], &resolved).unwrap().len(), 1);
    }

    #[test]
    fn empty_owned_blobs_returns_an_empty_list_with_no_decode_work() {
        let out = build_workspace_attachments(&[], &HashMap::new()).unwrap();
        assert!(out.is_empty());
    }

    #[test]
    fn under_both_caps_returns_exactly_the_decoded_attachments() {
        let owned = vec![blob("sha1", "image/png", 3)];
        let resolved = resolved_of(&[("sha1", b"abc")]);
        let out = build_workspace_attachments(&owned, &resolved).unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].sha256, "sha1");
        assert_eq!(out[0].mime, "image/png");
        assert_eq!(out[0].bytes, b"abc");
    }

    #[test]
    fn exactly_at_the_attachment_count_ceiling_succeeds() {
        // Positive control for the test below: the boundary itself must
        // still work, not just "under" it.
        let owned: Vec<BlobRow> = (0..WORKSPACE_MAX_ATTACHMENTS)
            .map(|i| blob(&format!("sha{i}"), "image/png", 1))
            .collect();
        let pairs: Vec<(&str, &[u8])> = owned
            .iter()
            .map(|b| (b.sha256.as_str(), b"x" as &[u8]))
            .collect();
        let resolved = resolved_of(&pairs);
        assert!(build_workspace_attachments(&owned, &resolved).is_ok());
    }

    #[test]
    fn exceeding_the_attachment_count_ceiling_is_rejected() {
        let owned: Vec<BlobRow> = (0..=WORKSPACE_MAX_ATTACHMENTS)
            .map(|i| blob(&format!("sha{i}"), "image/png", 1))
            .collect();
        let pairs: Vec<(&str, &[u8])> = owned
            .iter()
            .map(|b| (b.sha256.as_str(), b"x" as &[u8]))
            .collect();
        let resolved = resolved_of(&pairs);
        let err = build_workspace_attachments(&owned, &resolved).unwrap_err();
        assert!(err.contains(&WORKSPACE_MAX_ATTACHMENTS.to_string()));
    }

    #[test]
    fn exactly_at_the_byte_ceiling_succeeds() {
        let bytes = vec![0u8; WORKSPACE_MAX_BYTES];
        // the row's size stays inline-size: the ceiling under test is on the decoded bytes
        let owned = vec![blob("sha1", "image/png", 1)];
        let resolved = resolved_of(&[("sha1", bytes.as_slice())]);
        assert!(build_workspace_attachments(&owned, &resolved).is_ok());
    }

    #[test]
    fn exceeding_the_byte_ceiling_is_rejected_not_truncated() {
        let bytes = vec![0u8; WORKSPACE_MAX_BYTES + 1];
        let owned = vec![blob("sha1", "image/png", 1)];
        let resolved = resolved_of(&[("sha1", bytes.as_slice())]);
        let err = build_workspace_attachments(&owned, &resolved).unwrap_err();
        assert!(err.contains(&WORKSPACE_MAX_BYTES.to_string()));
    }
}
