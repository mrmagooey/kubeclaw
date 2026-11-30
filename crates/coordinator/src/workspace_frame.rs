//! The coordinator -> `kubeclaw-workspace-init` wire format (spec
//! §4/§5, docs/specs/2026-09-30-v2-tool-attachments.md). Both the
//! encoder (`jobs::k8s`, run as the server/coordinator) and the decoder
//! (this binary's own `unpack-workspace` subcommand, run as the init
//! container) live in this one crate, so this module is the single
//! definition of the byte layout -- there is no second copy that could
//! drift.
//!
//! Format: one frame per attachment, in order, then EOF (the
//! terminator -- no count, no sentinel frame):
//!   u32 BE header_len
//!   header_len bytes: UTF-8 JSON {"mime":"...","size":N,"sha256":"..."}
//!   u32 BE body_len     (must equal the header's "size")
//!   body_len bytes      raw file bytes (never base64)
//!
//! The decoder runs inside the pod it was fed into. The bytes on the wire
//! are coordinator-written today, but this module still treats them as
//! hostile input (defense in depth against a corrupted stream or a future
//! caller): every length taken off the wire is bounds-checked against a
//! fixed cap *before* it sizes an allocation, and the path-relevant
//! `sha256` a caller gets back is the decoder's own computed digest, never
//! the header's unverified string (see `decode_frames`).

use anyhow::{bail, Context};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::Read;

#[derive(Serialize, Deserialize)]
struct FrameHeader {
    mime: String,
    size: u64,
    sha256: String,
}

/// Caps on the two wire-supplied lengths, checked before either one sizes
/// an allocation. The real content limits are the spec's own
/// `WORKSPACE_MAX_ATTACHMENTS`/`WORKSPACE_MAX_BYTES` (A7), enforced earlier
/// in the pipeline (before a Job is even created) -- these are just the
/// hard ceiling against a corrupted or hostile length reaching
/// `vec![0u8; len]`, generous enough that no legitimate frame ever gets
/// near them.
const MAX_FRAME_HEADER_LEN: u32 = 64 * 1024; // 64 KiB -- a {mime,size,sha256} JSON object is well under 1 KiB.
const MAX_FRAME_BODY_LEN: u64 = 64 * 1024 * 1024; // 64 MiB -- generously above the spec's 20 MiB total cap.

/// Spec A7's own content caps (docs/specs/2026-09-30-v2-tool-attachments.md),
/// defined here -- the one module both this crate's decoder and Task 2/3's
/// `build_workspace_attachments`/encoder import from -- so the two sides of
/// the pipeline can never drift to two different numbers. The authoritative
/// enforcement point is upstream of this module, in
/// `build_workspace_attachments`, which rejects an oversized call *before*
/// a Job is even created (so the model sees a clean tool error, not a
/// decode failure deep inside a pod). `decode_frames` enforces the same two
/// numbers again, independently, as defense in depth: every caller today is
/// the coordinator's own `encode_frames` output, but a decoder that only
/// stays memory-safe because its only caller is well-behaved is one
/// assumption away from not being memory-safe at all.
pub const WORKSPACE_MAX_ATTACHMENTS: usize = 8;
pub const WORKSPACE_MAX_BYTES: usize = 20 * 1024 * 1024; // 20 MiB, summed decoded size.

#[derive(Debug, Clone, PartialEq)]
pub struct DecodedAttachment {
    pub sha256: String,
    pub mime: String,
    pub bytes: Vec<u8>,
}

/// `attachments` is `(sha256, mime, bytes)` -- plain borrowed tuples, not
/// `jobs::WorkspaceAttachment`, so this module has no dependency on
/// `jobs` (kept acyclic; `jobs::k8s` depends on THIS module, not the
/// other way around).
///
/// Takes borrowed `&str`/`&[u8]`, not owned `String`/`Vec<u8>` -- Task 2
/// (gap/followups-g1b): the one real caller (`jobs::k8s::foreground::feed_workspace`)
/// previously had to `.clone()` every attachment's `sha256`/`mime`/`bytes`
/// just to build the `Vec<(String, String, Vec<u8>)>` this function's old
/// signature demanded, on top of the copy this function already makes
/// into `out` -- a second full copy of every attachment's bytes for
/// nothing. Borrowing lets every caller hand over references to data it
/// already owns (`WorkspaceAttachment`'s own fields, here) with no clone
/// at all.
pub fn encode_frames(attachments: &[(&str, &str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    for (sha256, mime, bytes) in attachments {
        let header = FrameHeader {
            mime: mime.to_string(),
            size: bytes.len() as u64,
            sha256: sha256.to_string(),
        };
        let header_bytes = serde_json::to_vec(&header).expect("FrameHeader always serializes");
        out.extend_from_slice(&(header_bytes.len() as u32).to_be_bytes());
        out.extend_from_slice(&header_bytes);
        out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
        out.extend_from_slice(bytes);
    }
    out
}

fn read_u32(input: &mut impl Read) -> anyhow::Result<Option<u32>> {
    let mut buf = [0u8; 4];
    let mut read_so_far = 0;
    loop {
        let n = input.read(&mut buf[read_so_far..])?;
        if n == 0 {
            if read_so_far == 0 {
                return Ok(None); // clean EOF between frames -- the terminator
            }
            bail!("truncated frame: expected 4 length-prefix bytes, got {read_so_far}");
        }
        read_so_far += n;
        if read_so_far == 4 {
            return Ok(Some(u32::from_be_bytes(buf)));
        }
    }
}

/// Allocates exactly `len` bytes and fills them. Callers MUST bounds-check
/// `len` against a fixed cap before calling this -- `len` here is already
/// wire-supplied-and-capped by the time either call site below reaches it,
/// never a raw attacker-controlled `u32`/`u64` handed straight to
/// `vec![0u8; len]`.
fn read_exact_len(input: &mut impl Read, len: usize) -> anyhow::Result<Vec<u8>> {
    let mut buf = vec![0u8; len];
    input
        .read_exact(&mut buf)
        .context("truncated frame body/header")?;
    Ok(buf)
}

/// Decodes a full frame stream, validating each frame's sha256 as it
/// goes. Returns everything decoded, or the first validation error --
/// never a partial result (the init container writes nothing until this
/// returns `Ok`, per spec §4's "files and manifest.json are only
/// written once the entire stream has decoded cleanly"). Also enforces
/// `WORKSPACE_MAX_ATTACHMENTS`/`WORKSPACE_MAX_BYTES` (A7) directly, as
/// defense in depth alongside the per-frame length caps above -- see
/// those constants' own doc comment for why this is a second check, not
/// the authoritative one.
pub fn decode_frames(input: &mut impl Read) -> anyhow::Result<Vec<DecodedAttachment>> {
    let mut out = Vec::new();
    let mut total_bytes: usize = 0;
    loop {
        let Some(header_len) = read_u32(input)? else {
            return Ok(out); // clean EOF: no more frames
        };
        if out.len() >= WORKSPACE_MAX_ATTACHMENTS {
            bail!(
                "attachment count exceeds the {WORKSPACE_MAX_ATTACHMENTS}-attachment workspace limit"
            );
        }
        if header_len > MAX_FRAME_HEADER_LEN {
            bail!("frame header_len ({header_len}) exceeds the {MAX_FRAME_HEADER_LEN}-byte cap");
        }
        let header_bytes = read_exact_len(input, header_len as usize)?;
        let header: FrameHeader =
            serde_json::from_slice(&header_bytes).context("malformed frame header JSON")?;
        if header.size > MAX_FRAME_BODY_LEN {
            bail!(
                "frame declares size {} exceeding the {MAX_FRAME_BODY_LEN}-byte cap",
                header.size
            );
        }
        let Some(body_len) = read_u32(input)? else {
            bail!("truncated stream: header with no body length");
        };
        if body_len as u64 != header.size {
            bail!(
                "frame body_len ({body_len}) disagrees with header size ({})",
                header.size
            );
        }
        let bytes = read_exact_len(input, body_len as usize)?;
        let mut hasher = Sha256::new();
        hasher.update(&bytes);
        let computed = format!("{:x}", hasher.finalize());
        if !computed.eq_ignore_ascii_case(&header.sha256) {
            bail!(
                "frame sha256 mismatch: header claims {}, computed {computed}",
                header.sha256
            );
        }
        total_bytes += bytes.len();
        if total_bytes > WORKSPACE_MAX_BYTES {
            bail!(
                "cumulative attachment size ({total_bytes}) exceeds the {WORKSPACE_MAX_BYTES}-byte \
                 workspace limit"
            );
        }
        out.push(DecodedAttachment {
            // The decoder's own computed digest, not `header.sha256` --
            // both are verified equal (case-insensitively) above, but a
            // caller (`unpack_workspace`) derives a filename from this
            // field, and that derivation must never depend on a string
            // that merely *matched* an untrusted header rather than being
            // produced by this module itself. `computed` is always
            // lowercase hex, with no possibility of `/` or `..`.
            sha256: computed,
            mime: header.mime,
            bytes,
        });
    }
}

/// A4/§4's extension mapping -- cosmetic only (the manifest's own
/// `path` field is what a tool actually opens), so an unrecognized mime
/// falls back to `"bin"` rather than erroring. Sanitizes an audio
/// subtype to `[a-z0-9]`, capped at 16 characters, so this can never
/// itself introduce a `/` or `..` -- or a pathologically long component,
/// from a `mime` value well within `MAX_FRAME_HEADER_LEN` but
/// nonetheless not a real registered subtype -- into a filename, even
/// though the mime value here is already coordinator-trusted (it came
/// from `blob.rs`'s own allow-listed `BlobRow.mime`, never from a
/// channel/model-controlled string at this point) -- belt, not the only
/// thing keeping paths safe (A4's real guarantee is that NO untrusted
/// string ever becomes a path component at all).
pub fn extension_for_mime(mime: &str) -> String {
    const MAX_SANITIZED_SUBTYPE_LEN: usize = 16;
    match mime {
        "image/png" => "png".to_string(),
        "image/jpeg" => "jpg".to_string(),
        "image/gif" => "gif".to_string(),
        "image/webp" => "webp".to_string(),
        "application/pdf" => "pdf".to_string(),
        "text/plain" => "txt".to_string(),
        "text/markdown" => "md".to_string(),
        "text/csv" => "csv".to_string(),
        "application/json" => "json".to_string(),
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => {
            "docx".to_string()
        }
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => "xlsx".to_string(),
        "application/vnd.openxmlformats-officedocument.presentationml.presentation" => {
            "pptx".to_string()
        }
        _ => {
            let sub = mime.split('/').nth(1).unwrap_or("");
            let sanitized: String = sub
                .chars()
                .filter(|c| c.is_ascii_alphanumeric())
                .map(|c| c.to_ascii_lowercase())
                .take(MAX_SANITIZED_SUBTYPE_LEN)
                .collect();
            if sanitized.is_empty() {
                "bin".to_string()
            } else {
                sanitized
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sha256_hex(bytes: &[u8]) -> String {
        let mut hasher = Sha256::new();
        hasher.update(bytes);
        format!("{:x}", hasher.finalize())
    }

    #[test]
    fn round_trips_a_single_attachment_exactly() {
        let bytes = b"hello workspace".to_vec();
        let sha = sha256_hex(&bytes);
        let encoded = encode_frames(&[(sha.as_str(), "image/png", bytes.as_slice())]);
        let decoded = decode_frames(&mut &encoded[..]).expect("valid stream");
        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded[0].sha256, sha);
        assert_eq!(decoded[0].mime, "image/png");
        assert_eq!(decoded[0].bytes, bytes);
    }

    #[test]
    fn round_trips_multiple_attachments_in_order() {
        let a = (sha256_hex(b"aaa"), "image/png".to_string(), b"aaa".to_vec());
        let b = (
            sha256_hex(b"bbbbb"),
            "audio/wav".to_string(),
            b"bbbbb".to_vec(),
        );
        let encoded = encode_frames(&[
            (a.0.as_str(), a.1.as_str(), a.2.as_slice()),
            (b.0.as_str(), b.1.as_str(), b.2.as_slice()),
        ]);
        let decoded = decode_frames(&mut &encoded[..]).unwrap();
        assert_eq!(decoded.len(), 2);
        assert_eq!(decoded[0].bytes, a.2);
        assert_eq!(decoded[1].bytes, b.2);
    }

    /// Positive control for the "no attachments" case: a totally empty
    /// stream must decode to an empty list, not an error -- this is
    /// what the init container's own unit test (Task 1 Step 2) also
    /// exercises end to end against a real temp directory.
    #[test]
    fn an_empty_stream_decodes_to_an_empty_list() {
        let decoded = decode_frames(&mut &b""[..]).expect("empty stream is valid");
        assert!(decoded.is_empty());
    }

    #[test]
    fn a_corrupted_body_fails_the_sha256_check() {
        let bytes = b"original".to_vec();
        let sha = sha256_hex(&bytes);
        let mut encoded = encode_frames(&[(sha.as_str(), "image/png", bytes.as_slice())]);
        // Flip one byte inside the body (last byte of the stream).
        let last = encoded.len() - 1;
        encoded[last] ^= 0xFF;
        let err = decode_frames(&mut &encoded[..]).unwrap_err();
        assert!(err.to_string().contains("sha256 mismatch"));
    }

    #[test]
    fn a_body_len_disagreeing_with_header_size_is_rejected() {
        let bytes = b"abc".to_vec();
        let sha = sha256_hex(&bytes);
        let encoded = encode_frames(&[(sha.as_str(), "image/png", bytes.as_slice())]);
        // The body_len u32 immediately follows the header JSON; corrupt
        // it to disagree with the header's own "size" field. Simplest
        // reliable way: directly build a tampered stream with a
        // mismatched header/body_len pair.
        let header = br#"{"mime":"image/png","size":3,"sha256":"x"}"#;
        let mut tampered = Vec::new();
        tampered.extend_from_slice(&(header.len() as u32).to_be_bytes());
        tampered.extend_from_slice(header);
        tampered.extend_from_slice(&999u32.to_be_bytes()); // body_len != size
        tampered.extend_from_slice(b"abc");
        let err = decode_frames(&mut &tampered[..]).unwrap_err();
        assert!(err.to_string().contains("disagrees"));
        let _ = encoded; // keep the first (correct) encoding path exercised too
    }

    #[test]
    fn a_truncated_stream_mid_body_is_rejected_not_treated_as_done() {
        let bytes = b"0123456789".to_vec();
        let sha = sha256_hex(&bytes);
        let mut encoded = encode_frames(&[(sha.as_str(), "image/png", bytes.as_slice())]);
        encoded.truncate(encoded.len() - 3); // cut off the last 3 body bytes
        let err = decode_frames(&mut &encoded[..]).unwrap_err();
        assert!(err.to_string().to_lowercase().contains("truncated"));
    }

    #[test]
    fn a_truncated_stream_mid_header_is_rejected() {
        let bytes = b"abc".to_vec();
        let sha = sha256_hex(&bytes);
        let mut encoded = encode_frames(&[(sha.as_str(), "image/png", bytes.as_slice())]);
        // Cut off partway through the header JSON bytes (well past the
        // 4-byte header_len prefix, inside the header payload itself).
        encoded.truncate(6);
        let err = decode_frames(&mut &encoded[..]).unwrap_err();
        assert!(err.to_string().to_lowercase().contains("truncated"));
    }

    /// A malformed (non-JSON, or JSON missing a required field) header is
    /// rejected distinctly from a length mismatch.
    #[test]
    fn a_header_that_is_not_valid_json_is_rejected() {
        let mut tampered = Vec::new();
        let bad_header = b"not json";
        tampered.extend_from_slice(&(bad_header.len() as u32).to_be_bytes());
        tampered.extend_from_slice(bad_header);
        let err = decode_frames(&mut &tampered[..]).unwrap_err();
        assert!(err.to_string().to_lowercase().contains("malformed"));
    }

    /// A `header_len` far larger than any real header must be rejected
    /// before `read_exact_len` ever allocates a buffer that size -- this
    /// is what the Step 3 mutation check (removing this bound) targets.
    #[test]
    fn a_header_len_exceeding_the_cap_is_rejected() {
        let mut tampered = Vec::new();
        tampered.extend_from_slice(&(MAX_FRAME_HEADER_LEN + 1).to_be_bytes());
        // No header bytes needed: decode_frames must bail on the length
        // alone, before attempting to read them.
        let err = decode_frames(&mut &tampered[..]).unwrap_err();
        assert!(err.to_string().contains("header_len"));
    }

    /// A header that declares a `size` far larger than any real
    /// attachment must be rejected before the body is ever read, let
    /// alone allocated for.
    #[test]
    fn a_header_declared_size_exceeding_the_cap_is_rejected() {
        let header = format!(
            r#"{{"mime":"image/png","size":{},"sha256":"x"}}"#,
            MAX_FRAME_BODY_LEN + 1
        );
        let header_bytes = header.into_bytes();
        let mut tampered = Vec::new();
        tampered.extend_from_slice(&(header_bytes.len() as u32).to_be_bytes());
        tampered.extend_from_slice(&header_bytes);
        let err = decode_frames(&mut &tampered[..]).unwrap_err();
        assert!(err.to_string().contains("exceeding"));
    }

    fn one_byte_frames(n: usize) -> Vec<(String, String, Vec<u8>)> {
        (0..n)
            .map(|i| {
                let bytes = vec![i as u8];
                (sha256_hex(&bytes), "image/png".to_string(), bytes)
            })
            .collect()
    }

    /// `encode_frames` now borrows -- this is the owned-tuple-to-borrowed
    /// conversion every test with owned fixture data needs at the call
    /// site.
    fn borrowed(frames: &[(String, String, Vec<u8>)]) -> Vec<(&str, &str, &[u8])> {
        frames
            .iter()
            .map(|(s, m, b)| (s.as_str(), m.as_str(), b.as_slice()))
            .collect()
    }

    /// Positive control for the attachment-count cap: exactly
    /// `WORKSPACE_MAX_ATTACHMENTS` frames must still succeed.
    #[test]
    fn exactly_the_max_attachment_count_succeeds() {
        let frames = one_byte_frames(WORKSPACE_MAX_ATTACHMENTS);
        let encoded = encode_frames(&borrowed(&frames));
        let decoded = decode_frames(&mut &encoded[..]).expect("exactly at the cap must succeed");
        assert_eq!(decoded.len(), WORKSPACE_MAX_ATTACHMENTS);
    }

    /// A 9th frame (one more than `WORKSPACE_MAX_ATTACHMENTS`) must be
    /// rejected -- this is what the Step 3 (follow-up) mutation check
    /// targets.
    #[test]
    fn a_frame_count_exceeding_the_max_attachments_cap_is_rejected() {
        let frames = one_byte_frames(WORKSPACE_MAX_ATTACHMENTS + 1);
        let encoded = encode_frames(&borrowed(&frames));
        let err = decode_frames(&mut &encoded[..]).unwrap_err();
        assert!(err.to_string().contains("attachment count"));
    }

    /// Positive control for the cumulative-byte-total cap: a single
    /// attachment at exactly `WORKSPACE_MAX_BYTES` must still succeed.
    #[test]
    fn a_cumulative_body_total_exactly_at_the_cap_succeeds() {
        let bytes = vec![0u8; WORKSPACE_MAX_BYTES];
        let sha = sha256_hex(&bytes);
        let encoded = encode_frames(&[(sha.as_str(), "image/png", bytes.as_slice())]);
        let decoded = decode_frames(&mut &encoded[..]).expect("exactly at the cap must succeed");
        assert_eq!(decoded.len(), 1);
    }

    /// A second, tiny attachment that pushes the *running total* one byte
    /// over `WORKSPACE_MAX_BYTES` must be rejected, even though neither
    /// individual frame is anywhere near `MAX_FRAME_BODY_LEN` on its own.
    #[test]
    fn a_cumulative_body_total_exceeding_the_cap_is_rejected() {
        let a = vec![0u8; WORKSPACE_MAX_BYTES];
        let b = vec![1u8];
        let sha_a = sha256_hex(&a);
        let sha_b = sha256_hex(&b);
        let encoded = encode_frames(&[
            (sha_a.as_str(), "image/png", a.as_slice()),
            (sha_b.as_str(), "image/png", b.as_slice()),
        ]);
        let err = decode_frames(&mut &encoded[..]).unwrap_err();
        assert!(err.to_string().contains("cumulative attachment size"));
    }

    #[test]
    fn extension_for_mime_maps_the_allow_listed_image_types() {
        assert_eq!(extension_for_mime("image/png"), "png");
        assert_eq!(extension_for_mime("image/jpeg"), "jpg");
        assert_eq!(extension_for_mime("image/gif"), "gif");
        assert_eq!(extension_for_mime("image/webp"), "webp");
    }

    #[test]
    fn extension_for_mime_maps_the_admitted_document_types() {
        for (mime, ext) in [
            ("application/pdf", "pdf"),
            ("text/plain", "txt"),
            ("text/markdown", "md"),
            ("text/csv", "csv"),
            ("application/json", "json"),
            (
                "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
                "docx",
            ),
            (
                "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
                "xlsx",
            ),
            (
                "application/vnd.openxmlformats-officedocument.presentationml.presentation",
                "pptx",
            ),
        ] {
            assert_eq!(extension_for_mime(mime), ext, "{mime}");
        }
    }

    #[test]
    fn extension_for_mime_sanitizes_an_audio_subtype() {
        assert_eq!(extension_for_mime("audio/wav"), "wav");
        assert_eq!(extension_for_mime("audio/mpeg"), "mpeg");
    }

    /// A pathologically long mime subtype (well within `MAX_FRAME_HEADER_LEN`,
    /// so `decode_frames` would otherwise happily hand it to this function)
    /// must not survive sanitization into an equally long filename
    /// component.
    #[test]
    fn extension_for_mime_caps_the_sanitized_subtype_length() {
        let long_mime = format!("audio/{}", "a".repeat(10_000));
        let ext = extension_for_mime(&long_mime);
        assert_eq!(ext.len(), 16);
        assert!(ext.chars().all(|c| c.is_ascii_alphanumeric()));
    }

    /// Defense in depth (not the only thing keeping paths safe -- see
    /// this function's doc comment): no input, including a malicious
    /// subtype, ever produces a path-traversal component.
    #[test]
    fn extension_for_mime_never_produces_a_path_traversal_component() {
        for input in ["audio/../../etc/passwd", "audio/", "totally-unknown", ""] {
            let ext = extension_for_mime(input);
            assert!(
                !ext.contains('/') && !ext.contains(".."),
                "got {ext:?} from {input:?}"
            );
        }
    }
}
