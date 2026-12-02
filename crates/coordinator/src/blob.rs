//! The attachment blob upload server (docs/specs/2026-09-27-v2-attachments.md
//! A2, A3, A4, A7), bound to `blob_bind` (:9001) -- the port M2a declared
//! in every manifest and left dead ever since (`CoordinatorConfig::blob_bind`'s
//! own doc comment). Authenticated with the SAME `verify_channel_credential`
//! the gRPC `Register` frame uses (A3); T2/T3 cannot reach this port at all
//! (§3.1's T1-only NetworkPolicy clause, unchanged by this file).

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use futures::StreamExt;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;

/// A2: 5 MiB raw per attachment, independent of `Features.max_message_bytes`.
pub const MAX_ATTACHMENT_BYTES: usize = 5 * 1024 * 1024;

/// The hard maximum of the opt-in large attachment tier (docs/specs/2026-10-29-v2-small-interface-items.md C2); migration 0059
/// relaxes the blob size CHECK to exactly this.
pub const MAX_LARGE_ATTACHMENT_BYTES: usize = 64 * 1024 * 1024;

/// Reads `KUBECLAW_LARGE_ATTACHMENT_MAX_BYTES`. Unset is `MAX_ATTACHMENT_BYTES` (5 MiB), which means the large tier is OFF. A value
/// below the inline cap, above 64 MiB, or not a number is a startup error naming the variable.
pub fn parse_large_attachment_max_bytes(raw: Option<&str>) -> anyhow::Result<usize> {
    let Some(raw) = raw else {
        return Ok(MAX_ATTACHMENT_BYTES);
    };
    let n: usize = raw.trim().parse().map_err(|e| {
        anyhow::anyhow!("KUBECLAW_LARGE_ATTACHMENT_MAX_BYTES={raw:?} is not a number: {e}")
    })?;
    if n < MAX_ATTACHMENT_BYTES {
        anyhow::bail!(
            "KUBECLAW_LARGE_ATTACHMENT_MAX_BYTES={n} is below the minimum of {MAX_ATTACHMENT_BYTES} (the inline attachment cap; leave it unset to keep the large tier off)"
        );
    }
    if n > MAX_LARGE_ATTACHMENT_BYTES {
        anyhow::bail!(
            "KUBECLAW_LARGE_ATTACHMENT_MAX_BYTES={n} is above the maximum of {MAX_LARGE_ATTACHMENT_BYTES}"
        );
    }
    Ok(n)
}

/// A2's own compile-time check: this ceiling's base64 form (4/3 inflation)
/// plus a 64 KiB JSON-envelope allowance must stay under the unchanged
/// `hooks::MAX_INLINE_CONTENT_BYTES` (8 MiB) -- otherwise a full-size
/// attachment would guarantee-fail the `on_attachment` hook's own inline
/// ceiling on every call, which is exactly the bug N1 (coherence review
/// round 2) found against the OLD 8 MiB raw ceiling.
const _ATTACHMENT_FITS_INLINE_CEILING: () = {
    let base64_len = MAX_ATTACHMENT_BYTES.div_ceil(3) * 4;
    let envelope = 64 * 1024;
    assert!(
        base64_len + envelope < crate::turn::hooks::MAX_INLINE_CONTENT_BYTES,
        "MAX_ATTACHMENT_BYTES's base64 form plus envelope no longer fits inside MAX_INLINE_CONTENT_BYTES"
    );
};

/// A4: images the LLM can consume inline.
const ALLOWED_IMAGE_MIME: &[&str] = &["image/png", "image/jpeg", "image/gif", "image/webp"];

/// G5a: the document types an inbound upload admits (spec 3.1). Exact match, no wildcards; content is never checked against the
/// declared type (as for images and audio). The list is closed: nothing a browser treats as active content is on it.
pub const ALLOWED_DOCUMENT_MIME: &[&str] = &[
    "application/pdf",
    "text/plain",
    "text/markdown",
    "text/csv",
    "application/json",
    "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
    "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
    "application/vnd.openxmlformats-officedocument.presentationml.presentation",
];

/// What an admitted inbound attachment is, for routing it to `on_attachment` hooks (spec 3.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachmentKind {
    Image,
    Audio,
    Document,
}

impl AttachmentKind {
    /// The `type` of the `on_attachment` block for this kind (`hook-on-attachment-args.schema.json`).
    pub fn hook_type(self) -> &'static str {
        match self {
            AttachmentKind::Image => "image",
            AttachmentKind::Audio => "audio",
            AttachmentKind::Document => "document",
        }
    }
}

/// #74: a `Content-Type` is a media type plus optional `;`-parameters
/// (`image/png; charset=binary`), and media types are case-insensitive.
/// Trim, lowercase and drop everything from the first `;`; the allow-list
/// then matches EXACTLY on what is left (`image/pngx` stays refused). The
/// normalised value is also what is stored and returned as the blob's mime.
pub fn normalize_mime(raw: &str) -> String {
    raw.split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

/// RFC 6838 section 4.2 restricted-name: 1 to 127 characters of lowercase ASCII letters, digits and `!#$&^_.+-`
/// (input is already lowercased by `normalize_mime`). The `audio/*` subtype must be one, so a stored mime can never carry
/// brackets, spaces or other text that would forge part of the model-facing attachment label.
fn is_restricted_name(subtype: &str) -> bool {
    (1..=127).contains(&subtype.len())
        && subtype.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"!#$&^_.+-".contains(&b))
}

/// The single mapping from an ALREADY normalised MIME to its kind, or `None` when inbound uploads do not admit it. Upload
/// admission, the hook descriptors and the coverage checks all go through it, so no admitted type can be skipped.
pub fn attachment_kind(mime: &str) -> Option<AttachmentKind> {
    if ALLOWED_IMAGE_MIME.contains(&mime) {
        Some(AttachmentKind::Image)
    } else if mime.strip_prefix("audio/").is_some_and(is_restricted_name) {
        Some(AttachmentKind::Audio)
    } else if ALLOWED_DOCUMENT_MIME.contains(&mime) {
        Some(AttachmentKind::Document)
    } else {
        None
    }
}

pub fn mime_allowed(mime: &str) -> bool {
    attachment_kind(&normalize_mime(mime)).is_some()
}

/// F1 follow-up (att-f1-brief.md): whole-request timeout for a blob
/// upload, sized for a full `MAX_ATTACHMENT_BYTES` transfer on a slow
/// link (not typical-case latency). A stalled upload (headers done, body
/// trickling or stopped) is terminated at this point and answered 408.
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(120);

/// F1 follow-up: max uploads the server will read a body for at once.
/// `read_capped_body` buffers up to `MAX_ATTACHMENT_BYTES` per in-flight
/// upload, so N concurrent uploads cost up to N x 5 MiB with nothing
/// bounding N -- this caps that at `DEFAULT_MAX_CONCURRENT_UPLOADS` x
/// 5 MiB (~80 MiB). Requests over the limit are refused immediately with
/// 503 rather than queued: the brief allowed either "wait briefly or get
/// 503"; an immediate refusal is the one that never grows a wait queue of
/// its own (no new buffering behavior to reason about).
pub const DEFAULT_MAX_CONCURRENT_UPLOADS: usize = 16;

/// C4: large (over 5 MiB) uploads read at once, in addition to the 16-permit gate. Memory: each large upload costs about 2-3x its
/// body at worst (Vec growth slack of up to ~2x capacity, plus the copy sqlx makes when binding the bytes), so two concurrent 64 MiB
/// uploads can briefly use a few hundred MiB, on top of 16 x 5 MiB for the small ones.
pub const MAX_LARGE_UPLOADS: usize = 2;

/// Large (over 5 MiB) blob READS at once, shared by `GET /v1/blobs/:sha` and the gateway's `GET /v1/attachments/:handle`. Memory: a read
/// loads the whole row (up to 64 MiB) and the response body takes that buffer by move (no copy), so at most `MAX_LARGE_READS` blobs of up to
/// 64 MiB (~256 MiB) are held at once, each until its body has been sent or dropped (the permit rides inside the body); the 16-permit blob
/// gate and the gateway's 64 in-flight permits bound nothing near that. Small blobs never take a permit.
pub const MAX_LARGE_READS: usize = 4;

/// A response body over `bytes` that owns `permit` (if any): the permit is released when the body is dropped after being sent (or abandoned),
/// not when the handler returns. No permit (a small blob): a plain in-memory body.
pub(crate) fn body_holding(bytes: Vec<u8>, permit: Option<tokio::sync::OwnedSemaphorePermit>) -> axum::body::Body {
    use futures::StreamExt;
    match permit {
        None => axum::body::Body::from(bytes),
        Some(permit) => axum::body::Body::from_stream(futures::stream::once(std::future::ready(Ok::<_, std::convert::Infallible>(
            bytes::Bytes::from(bytes),
        ))).map(move |chunk| {
            let _owned = &permit;
            chunk
        })),
    }
}

pub struct BlobState {
    pub pool: sqlx::PgPool,
    /// See `DEFAULT_REQUEST_TIMEOUT`. A state field (not a baked-in
    /// constant on the layer) so a test can use a short duration instead
    /// of waiting on production's 120s -- never an env var or a
    /// `cfg(test)` branch.
    pub request_timeout: Duration,
    /// See `DEFAULT_MAX_CONCURRENT_UPLOADS`.
    pub max_concurrent_uploads: usize,
    /// The effective upload ceiling (`parse_large_attachment_max_bytes`): `MAX_ATTACHMENT_BYTES` means the large tier is off.
    pub large_max_bytes: usize,
    /// `MAX_LARGE_UPLOADS` permits, taken when a body first exceeds `MAX_ATTACHMENT_BYTES` and held until it is stored.
    pub large_uploads: Arc<Semaphore>,
    /// `MAX_LARGE_READS` permits, taken before a blob above `MAX_ATTACHMENT_BYTES` is loaded for a read; the gateway holds the SAME Arc.
    pub large_reads: Arc<Semaphore>,
    /// What `POST /v1/channel-token` needs to sign a renewal. `None` (tests that only exercise blobs) means the
    /// route answers 503: it never mints without them.
    pub token_minting: Option<TokenMinting>,
    /// What `/healthz` reports: the process-global loop registry in production; a test injects its own.
    pub loop_health: crate::supervise::LoopHealth,
}

/// The signing half of `POST /v1/channel-token`: the same keyring and live catalog the admin mint route uses, and
/// the same configured maximum TTL (`KUBECLAW_CHANNEL_TOKEN_MAX_TTL_SECS`).
pub struct TokenMinting {
    pub keyring: kubeclaw_broker::KeyRing,
    pub catalog: Arc<kubeclaw_broker::Catalog>,
    pub max_ttl_secs: u64,
}

impl BlobState {
    pub fn new(pool: sqlx::PgPool) -> Self {
        Self {
            pool,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            max_concurrent_uploads: DEFAULT_MAX_CONCURRENT_UPLOADS,
            large_max_bytes: MAX_ATTACHMENT_BYTES,
            large_uploads: Arc::new(Semaphore::new(MAX_LARGE_UPLOADS)),
            large_reads: Arc::new(Semaphore::new(MAX_LARGE_READS)),
            token_minting: None,
            loop_health: crate::supervise::LoopHealth::global(),
        }
    }

    /// Test seam: the loop-health view `/healthz` answers from.
    pub fn with_loop_health(mut self, health: crate::supervise::LoopHealth) -> Self {
        self.loop_health = health;
        self
    }

    /// Production wiring (`main` passes the parsed `KUBECLAW_LARGE_ATTACHMENT_MAX_BYTES`); unset keeps `MAX_ATTACHMENT_BYTES` (tier off).
    pub fn with_large_attachment_max_bytes(mut self, large_max_bytes: usize) -> Self {
        self.large_max_bytes = large_max_bytes;
        self
    }

    /// Production wiring: the large-read semaphore the workload gateway also holds (`GatewayState::with_large_reads`).
    pub fn with_large_reads(mut self, large_reads: Arc<Semaphore>) -> Self {
        self.large_reads = large_reads;
        self
    }

    /// Enables `POST /v1/channel-token` (production `main` always does).
    pub fn with_channel_token_minting(
        mut self,
        keyring: kubeclaw_broker::KeyRing,
        catalog: Arc<kubeclaw_broker::Catalog>,
        max_ttl_secs: u64,
    ) -> Self {
        self.token_minting = Some(TokenMinting {
            keyring,
            catalog,
            max_ttl_secs,
        });
        self
    }

    /// Test-only override -- production always constructs via `new` and
    /// keeps `DEFAULT_REQUEST_TIMEOUT`.
    pub fn with_request_timeout(mut self, request_timeout: Duration) -> Self {
        self.request_timeout = request_timeout;
        self
    }

    /// Test-only override -- production always constructs via `new` and
    /// keeps `DEFAULT_MAX_CONCURRENT_UPLOADS`.
    pub fn with_max_concurrent_uploads(mut self, max_concurrent_uploads: usize) -> Self {
        self.max_concurrent_uploads = max_concurrent_uploads;
        self
    }
}

enum CapOutcome {
    /// `large` is the held large permit, if the body crossed 5 MiB; the caller keeps it until the row is stored.
    Ok { bytes: Vec<u8>, sha256_hex: String, large: Option<tokio::sync::OwnedSemaphorePermit> },
    /// Over `limit` (`MAX_ATTACHMENT_BYTES`, or the large ceiling once the permit was taken).
    TooLarge { limit: usize },
    /// Both large permits are taken.
    LargeBusy,
    /// The layer-1 query failed: the upload is refused, never accepted.
    CheckFailed,
}

/// Reads `body` incrementally, hashing as it goes. Up to `MAX_ATTACHMENT_BYTES` this is A3's rejected-mid-read cap. When the running size
/// would FIRST exceed it (C15, before the crossing chunk is appended): tier off -> `TooLarge`; C7 layer 1 (some registered capability
/// opted in with `by_handle`) false -> `TooLarge` at the inline cap; then one of `MAX_LARGE_UPLOADS` permits (no queueing); then the
/// limit becomes `large_max_bytes`. The crossing chunk is only appended after the checks.
async fn read_capped_body(body: Body, state: &BlobState) -> anyhow::Result<CapOutcome> {
    let mut stream = body.into_data_stream();
    let mut hasher = Sha256::new();
    let mut buf: Vec<u8> = Vec::new();
    let mut limit = MAX_ATTACHMENT_BYTES;
    let mut permit: Option<tokio::sync::OwnedSemaphorePermit> = None;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| anyhow::anyhow!("reading upload body: {e}"))?;
        if buf.len() + chunk.len() > limit {
            if permit.is_some() || state.large_max_bytes <= MAX_ATTACHMENT_BYTES {
                return Ok(CapOutcome::TooLarge { limit });
            }
            match kubeclaw_store::capability::any_by_handle_attachment_hook(&state.pool).await {
                Ok(true) => {}
                Ok(false) => {
                    tracing::warn!("rejecting large blob upload: no by_handle hook registered");
                    return Ok(CapOutcome::TooLarge { limit });
                }
                Err(e) => {
                    tracing::error!(error = %e, "large upload layer-1 check failed; refusing the upload");
                    return Ok(CapOutcome::CheckFailed);
                }
            }
            match state.large_uploads.clone().try_acquire_owned() {
                Ok(p) => permit = Some(p),
                Err(_) => return Ok(CapOutcome::LargeBusy),
            }
            limit = state.large_max_bytes;
            if buf.len() + chunk.len() > limit {
                return Ok(CapOutcome::TooLarge { limit });
            }
        }
        hasher.update(&chunk);
        buf.extend_from_slice(&chunk);
    }
    let sha256_hex = format!("{:x}", hasher.finalize());
    Ok(CapOutcome::Ok { bytes: buf, sha256_hex, large: permit })
}

fn bearer_credential(headers: &HeaderMap) -> Option<String> {
    headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::to_string)
}

const INSTANCE_HEADER: &str = "x-kubeclaw-instance";

/// The (instance, credential) pair a blob request authenticates with, shared by upload and fetch.
/// The channel-prefixed pair (`x-kubeclaw-channel-instance` + `x-kubeclaw-channel-credential`, the same as
/// the gRPC `Session` and `/v1/channel-token`) is preferred; the legacy pair (`x-kubeclaw-instance` +
/// `Authorization: Bearer`) is still accepted. If EITHER channel-prefixed header is present the new pair is
/// used exclusively (a missing half is a 401); the two pairs are never mixed.
#[allow(clippy::result_large_err)]
fn blob_auth(headers: &HeaderMap) -> Result<(String, String), axum::response::Response> {
    // Present means present, parsable or not: an unreadable channel-prefixed header is a 401, never a reason
    // to fall back to the legacy pair.
    if headers.contains_key(CHANNEL_INSTANCE_HEADER)
        || headers.contains_key(CHANNEL_CREDENTIAL_HEADER)
    {
        let get = |name: &str| {
            headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        };
        return match (get(CHANNEL_INSTANCE_HEADER), get(CHANNEL_CREDENTIAL_HEADER)) {
            (Some(i), Some(c)) => Ok((i, c)),
            _ => Err((
                StatusCode::UNAUTHORIZED,
                "x-kubeclaw-channel-instance and x-kubeclaw-channel-credential must both be present and valid",
            )
                .into_response()),
        };
    }
    let get = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
    };
    let Some(instance_id) = get(INSTANCE_HEADER) else {
        return Err((
            StatusCode::UNAUTHORIZED,
            "missing x-kubeclaw-channel-instance header",
        )
            .into_response());
    };
    let Some(credential) = bearer_credential(headers) else {
        return Err((
            StatusCode::UNAUTHORIZED,
            "missing x-kubeclaw-channel-credential header (or authorization: Bearer <credential>)",
        )
            .into_response());
    };
    Ok((instance_id, credential))
}

async fn upload_blob(
    State(state): State<Arc<BlobState>>,
    headers: HeaderMap,
    body: Body,
) -> axum::response::Response {
    let (instance_id, credential) = match blob_auth(&headers) {
        Ok(pair) => pair,
        Err(resp) => return resp,
    };
    let mime = headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(normalize_mime)
        .unwrap_or_default();
    if !mime_allowed(&mime) {
        tracing::warn!(instance_id = ?instance_id, mime = ?mime, "rejecting blob upload: mime not in the attachment allow-list");
        return (
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "mime type not allowed for attachments",
        )
            .into_response();
    }

    // Auth checked (and mime-rejected) BEFORE the body is read at all --
    // an unauthenticated or bad-credential request never causes the
    // server to buffer/hash a single byte of it.
    match crate::channel::auth::verify_channel_credential(&state.pool, &instance_id, &credential)
        .await
    {
        Ok(true) => {}
        Ok(false) => {
            // Debug-escaped: never leak whether `instance_id` exists, only
            // that the presented credential was refused.
            tracing::warn!(instance_id = ?instance_id, "rejecting blob upload: credential did not match this channel instance");
            return (
                StatusCode::UNAUTHORIZED,
                "credential did not match this channel instance",
            )
                .into_response();
        }
        Err(e) => {
            tracing::error!(error = %e, instance_id = ?instance_id, "blob upload credential verification failed");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                "credential verification failed",
            )
                .into_response();
        }
    }

    let (bytes, sha256_hex, _large_permit) = match read_capped_body(body, &state).await {
        Ok(CapOutcome::Ok { bytes, sha256_hex, large }) => (bytes, sha256_hex, large),
        Ok(CapOutcome::TooLarge { limit }) => {
            tracing::warn!(instance_id = ?instance_id, limit, "rejecting blob upload: exceeds the attachment ceiling");
            return (
                StatusCode::PAYLOAD_TOO_LARGE,
                format!("attachment exceeds the {limit}-byte ceiling"),
            )
                .into_response();
        }
        Ok(CapOutcome::LargeBusy) => {
            tracing::warn!(instance_id = ?instance_id, "rejecting large blob upload: both large permits are taken");
            return (StatusCode::SERVICE_UNAVAILABLE, "too many concurrent large uploads").into_response();
        }
        Ok(CapOutcome::CheckFailed) => {
            return (StatusCode::INTERNAL_SERVER_ERROR, "storing attachment failed").into_response();
        }
        Err(e) => {
            tracing::error!(error = %e, instance_id = ?instance_id, "reading blob upload body failed");
            return (StatusCode::BAD_REQUEST, "failed to read upload body").into_response();
        }
    };
    let size = bytes.len() as i64;

    let blob = match kubeclaw_store::attachment::insert_blob(
        &state.pool,
        &instance_id,
        &sha256_hex,
        &mime,
        size,
        &bytes,
    )
    .await
    {
        Ok(b) => b,
        Err(e) => {
            tracing::error!(error = %e, instance_id = ?instance_id, "storing blob failed");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                "storing attachment failed",
            )
                .into_response();
        }
    };

    // A7: opportunistic, best-effort -- a failed sweep must never fail
    // the upload it happened to ride along with. One bounded batch; the
    // retention `blob` class does the rest.
    if let Err(e) = kubeclaw_store::attachment::sweep_orphaned_blobs_batch(&state.pool, 100).await {
        tracing::warn!(error = %e, "opportunistic blob GC sweep failed");
    }

    let body: Value = json!({
        "uri": format!("blob:sha256:{}", blob.sha256),
        "mime": blob.mime,
        "size": blob.size,
        "sha256": blob.sha256,
    });
    (StatusCode::CREATED, Json(body)).into_response()
}

fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// `GET /v1/blobs/:sha256` (spec §6.4, R4): an adapter fetches a blob the
/// coordinator named in an `AttachmentRef`. Same credential check as upload,
/// BEFORE any blob read; the lookup is scoped to the CREDENTIAL's instance --
/// unknown and other-instance-owned are the identical empty 404. The response
/// is always an attachment with nosniff: the coordinator never renders content.
async fn fetch_blob(
    State(state): State<Arc<BlobState>>,
    Path(sha256): Path<String>,
    headers: HeaderMap,
) -> axum::response::Response {
    let (instance_id, credential) = match blob_auth(&headers) {
        Ok(pair) => pair,
        Err(resp) => return resp,
    };
    match crate::channel::auth::verify_channel_credential(&state.pool, &instance_id, &credential)
        .await
    {
        Ok(true) => {}
        Ok(false) => {
            tracing::warn!(instance_id = ?instance_id, "rejecting blob fetch: credential did not match this channel instance");
            return (
                StatusCode::UNAUTHORIZED,
                "credential did not match this channel instance",
            )
                .into_response();
        }
        Err(e) => {
            tracing::error!(error = %e, instance_id = ?instance_id, "blob fetch credential verification failed");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                "credential verification failed",
            )
                .into_response();
        }
    }
    if !is_sha256_hex(&sha256) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let row = match kubeclaw_store::attachment::fetch_owned_blob(&state.pool, &instance_id, &sha256)
        .await
    {
        Ok(Some(row)) => row,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(e) => {
            tracing::error!(error = %e, instance_id = ?instance_id, "blob fetch lookup failed");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    // Only a blob above the inline cap takes a read permit (no queueing), held until the response owns the bytes; the size came from
    // the row above, so refusing never loads the blob.
    let large_permit = if row.size > MAX_ATTACHMENT_BYTES as i64 {
        match state.large_reads.clone().try_acquire_owned() {
            Ok(p) => Some(p),
            Err(_) => {
                return (StatusCode::SERVICE_UNAVAILABLE, "too many concurrent large downloads").into_response();
            }
        }
    } else {
        None
    };
    let bytes = match kubeclaw_store::attachment::fetch_blob_bytes(
        &state.pool,
        &instance_id,
        &sha256,
    )
    .await
    {
        Ok(Some(b)) => b,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(e) => {
            tracing::error!(error = %e, instance_id = ?instance_id, "blob fetch read failed");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    use axum::http::header::{
        CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_TYPE, X_CONTENT_TYPE_OPTIONS,
    };
    // Defence in depth: only a type either allow-list knows (outbound
    // `ALLOWED_MIME`, or the inbound upload rule: images, audio/* and the eight
    // documents) is echoed; anything else is served as opaque bytes.
    // Normalised too, so a legacy row stored before upload normalisation
    // (e.g. "IMAGE/PNG") is served as "image/png".
    let stored_mime = normalize_mime(&row.mime);
    let content_type = if kubeclaw_store::attachment::ALLOWED_MIME.contains(&stored_mime.as_str())
        || mime_allowed(&stored_mime)
    {
        stored_mime
    } else {
        "application/octet-stream".to_string()
    };
    let len = bytes.len();
    (
        StatusCode::OK,
        [
            (axum::http::header::CONTENT_LENGTH, len.to_string()),
            (CONTENT_TYPE, content_type),
            (CONTENT_DISPOSITION, "attachment".to_string()),
            (X_CONTENT_TYPE_OPTIONS, "nosniff".to_string()),
            (CACHE_CONTROL, "private, no-store".to_string()),
        ],
        body_holding(bytes, large_permit),
    )
        .into_response()
}

/// F1 follow-up: rejects a request outright (503) once
/// `state.max_concurrent_uploads` uploads are already being read, rather
/// than queuing it -- see `DEFAULT_MAX_CONCURRENT_UPLOADS`'s doc comment
/// for why. Wraps the whole router (auth, mime-check, AND body read), so
/// a queued-out request never even reaches `verify_channel_credential`,
/// let alone `read_capped_body`.
async fn concurrency_limit_layer(
    State(permits): State<Arc<Semaphore>>,
    req: Request,
    next: middleware::Next,
) -> axum::response::Response {
    match permits.try_acquire() {
        Ok(_permit) => next.run(req).await,
        Err(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            "too many concurrent uploads",
        )
            .into_response(),
    }
}

const CHANNEL_CREDENTIAL_HEADER: &str = crate::channel::auth::CRED_HEADER;
const CHANNEL_INSTANCE_HEADER: &str = "x-kubeclaw-channel-instance";
/// A renewal body is at most `{"ttl_secs": <u64>}`; anything bigger is refused before it is parsed.
const MAX_RENEW_BODY_BYTES: usize = 1024;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RenewRequest {
    #[serde(default)]
    ttl_secs: Option<u64>,
    /// A narrower token: a non-empty, duplicate-free subset of the channel type's `allowed_entries`. Absent means all.
    #[serde(default)]
    entries: Option<Vec<String>>,
}

/// `POST /v1/channel-token`: a channel adapter renews its own tunnel/broker token. Authenticated exactly like the
/// gRPC `Session` (`x-kubeclaw-channel-credential`, checked by `verify_channel_credential`) plus the instance it
/// claims (`x-kubeclaw-channel-instance`); mints for THAT instance only, with the entries its channel type's
/// `allowed_entries` names. Body (optional): `{"ttl_secs": n, "entries": [..]}`: ttl 1..=max (default the max); entries a non-empty subset of allowed_entries (default all). Response:
/// `{"token", "expires_at"}`.
async fn renew_channel_token(
    State(state): State<Arc<BlobState>>,
    headers: HeaderMap,
    body: Body,
) -> Result<Json<Value>, crate::admin::AdminError> {
    use crate::admin::AdminError;
    let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    let (Some(instance_id), Some(credential)) = (
        header(CHANNEL_INSTANCE_HEADER),
        header(CHANNEL_CREDENTIAL_HEADER),
    ) else {
        return Err(AdminError::unauthorized_channel());
    };
    match crate::channel::auth::verify_channel_credential(&state.pool, instance_id, credential)
        .await
    {
        Ok(true) => {}
        Ok(false) => {
            tracing::warn!(instance_id = ?instance_id, "rejecting channel-token renewal: credential did not match this channel instance");
            return Err(AdminError::unauthorized_channel());
        }
        Err(e) => {
            tracing::error!(error = %e, instance_id = ?instance_id, "channel-token renewal credential verification failed");
            return Err(AdminError::internal());
        }
    }
    let Some(minting) = &state.token_minting else {
        return Err(AdminError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "token renewal is not enabled on this listener",
        ));
    };
    let raw = axum::body::to_bytes(body, MAX_RENEW_BODY_BYTES)
        .await
        .map_err(|_| {
            AdminError::bad_request("invalid_body", "request body too large or unreadable")
        })?;
    let req: RenewRequest = if raw.iter().all(u8::is_ascii_whitespace) {
        RenewRequest {
            ttl_secs: None,
            entries: None,
        }
    } else {
        serde_json::from_slice(&raw).map_err(|_| {
            AdminError::bad_request(
                "invalid_body",
                "body must be {\"ttl_secs\": <integer>} or empty",
            )
        })?
    };
    let ttl_secs = req.ttl_secs.unwrap_or(minting.max_ttl_secs);
    let ttl = crate::admin::check_ttl(ttl_secs, minting.max_ttl_secs)?;

    let instance = kubeclaw_store::registry::get_channel_instance(&state.pool, instance_id)
        .await
        .map_err(|_| AdminError::internal())?
        .ok_or_else(AdminError::unauthorized_channel)?;
    let manifest = kubeclaw_store::registry::get_channel(&state.pool, &instance.type_)
        .await
        .map_err(|_| AdminError::internal())?
        .ok_or_else(AdminError::internal)?;
    if manifest.allowed_entries.is_empty() {
        return Err(AdminError::bad_request(
            "no_allowed_entries",
            "this channel type has an empty allowed_entries -- nothing to mint",
        ));
    }
    let requested: Vec<String> = match req.entries {
        None => manifest.allowed_entries.clone(),
        Some(entries) => {
            let bad =
                |msg: String| AdminError::bad_request("invalid_entries", msg).with_field("entries");
            if entries.is_empty() {
                return Err(bad(
                    "entries must not be an empty list -- omit it to renew every allowed entry"
                        .into(),
                ));
            }
            let mut seen = std::collections::HashSet::new();
            if let Some(dup) = entries.iter().find(|e| !seen.insert(e.as_str())) {
                return Err(bad(format!(
                    "entries must not contain a duplicate id: {dup:?}"
                )));
            }
            let outside: Vec<&String> = entries
                .iter()
                .filter(|e| !manifest.allowed_entries.contains(e))
                .collect();
            if !outside.is_empty() {
                return Err(bad(format!(
                    "entries outside this channel type's allowed_entries: {outside:?}"
                )));
            }
            entries
        }
    };
    // Principal label: the instance id (the adapter holds no admin identity; the audit row's `via` names it too).
    let token = crate::admin::mint_for_entries(
        &minting.keyring,
        &minting.catalog,
        &manifest,
        &requested,
        instance_id,
        instance_id,
        ttl,
    )?;
    let via = format!("channel:{instance_id}");
    crate::admin::audit_channel_token_mint(
        &state.pool,
        None,
        instance_id,
        &format!("renewed by the channel instance, ttl {ttl_secs}s"),
        Some(&via),
    )
    .await;
    Ok(Json(json!({
        "token": token,
        "expires_at": crate::admin::channel_token_expires_at(ttl),
    })))
}

pub fn router(state: Arc<BlobState>) -> Router {
    let request_timeout = state.request_timeout;
    let permits = Arc::new(Semaphore::new(state.max_concurrent_uploads));
    let health = state.loop_health.clone();
    Router::new()
        .route("/v1/blobs", post(upload_blob))
        .route("/v1/blobs/:sha256", get(fetch_blob))
        .route("/v1/channel-token", post(renew_channel_token))
        // Outermost first: the concurrency gate runs before the
        // per-request timer starts, so a 503 never counts against
        // `request_timeout`'s budget.
        .layer(middleware::from_fn_with_state(
            request_timeout,
            crate::net::request_timeout_layer,
        ))
        .layer(middleware::from_fn_with_state(
            permits,
            concurrency_limit_layer,
        ))
        .with_state(state)
        .merge(crate::net::healthz_router(health))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_four_image_types_and_every_audio_type_are_allowed() {
        assert!(mime_allowed("image/png"));
        assert!(mime_allowed("image/jpeg"));
        assert!(mime_allowed("image/gif"));
        assert!(mime_allowed("image/webp"));
        assert!(mime_allowed("audio/wav"));
        assert!(mime_allowed("audio/mpeg"));
    }

    #[test]
    fn a_malformed_audio_subtype_is_refused_and_valid_ones_are_kept() {
        for hostile in [
            "audio/x] [attachment att_deadbeefdead: evil",
            "audio/ogg evil",
            "audio/",
            "audio/a[b",
            "audio/a\u{FF3B}b",
            "audio/a/b",
            "audio/\u{00e9}",
        ] {
            assert!(!mime_allowed(hostile), "{hostile:?} must be refused");
        }
        assert!(!mime_allowed(&format!("audio/{}", "a".repeat(128))));
        assert!(mime_allowed(&format!("audio/{}", "a".repeat(127))));
        assert!(mime_allowed("audio/ogg"));
        assert!(mime_allowed("audio/x-m4a"));
        assert!(mime_allowed("audio/vnd.wave+xml"));
    }

    #[test]
    fn mime_parameters_case_and_whitespace_are_normalised_before_matching() {
        assert!(mime_allowed("IMAGE/PNG"));
        assert!(mime_allowed("image/png; charset=binary"));
        assert!(mime_allowed(" image/png "));
        assert!(mime_allowed("audio/ogg; codecs=opus"));
        assert_eq!(normalize_mime("image/png; charset=binary"), "image/png");
        assert_eq!(normalize_mime(" IMAGE/Png ;x=y"), "image/png");
        assert_eq!(normalize_mime("audio/ogg; codecs=opus"), "audio/ogg");
    }

    #[test]
    fn normalising_never_widens_the_allow_list() {
        assert!(!mime_allowed("image/svg+xml"));
        assert!(!mime_allowed("image/pngx"));
        assert!(!mime_allowed("image/png+evil"));
        assert!(!mime_allowed(""));
        assert!(!mime_allowed("; image/png"));
        // Non-ASCII lookalikes: to_ascii_lowercase must not fold U+212A
        // (Kelvin sign) or U+0131 (dotless i) onto ASCII letters.
        assert!(!mime_allowed("image/png\u{212A}"));
        assert!(!mime_allowed("aud\u{0131}o/ogg"));
        assert!(!mime_allowed("\u{212A}image/png"));
    }

    #[test]
    fn every_other_mime_is_rejected() {
        assert!(!mime_allowed("video/mp4"));
        // Positive control above (audio/wav) already proves the wildcard
        // itself works; this proves it doesn't over-match a near-miss.
        assert!(!mime_allowed("audiophile/wav"));
    }

    const EIGHT_DOCUMENTS: [&str; 8] = [
        "application/pdf",
        "text/plain",
        "text/markdown",
        "text/csv",
        "application/json",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "application/vnd.openxmlformats-officedocument.presentationml.presentation",
    ];

    #[test]
    fn the_admitted_document_list_is_exactly_the_eight_types() {
        let mut got: Vec<&str> = ALLOWED_DOCUMENT_MIME.to_vec();
        got.sort();
        let mut want = EIGHT_DOCUMENTS.to_vec();
        want.sort();
        assert_eq!(got, want);
    }

    #[test]
    fn every_admitted_mime_maps_to_a_kind_so_none_can_be_skipped() {
        for m in ALLOWED_IMAGE_MIME {
            assert_eq!(attachment_kind(m), Some(AttachmentKind::Image), "{m}");
        }
        for m in ["audio/wav", "audio/mpeg", "audio/ogg", "audio/flac"] {
            assert_eq!(attachment_kind(m), Some(AttachmentKind::Audio), "{m}");
        }
        for m in EIGHT_DOCUMENTS {
            assert_eq!(attachment_kind(m), Some(AttachmentKind::Document), "{m}");
            assert!(mime_allowed(m), "{m}");
        }
        // mime_allowed is exactly "the normalised type has a kind".
        for m in [
            "IMAGE/PNG",
            "text/csv; charset=utf-8",
            " Application/PDF ",
            "video/mp4",
            "",
        ] {
            assert_eq!(
                mime_allowed(m),
                attachment_kind(&normalize_mime(m)).is_some(),
                "{m:?}"
            );
        }
    }

    #[test]
    fn hook_types_match_the_schema_enum() {
        assert_eq!(AttachmentKind::Image.hook_type(), "image");
        assert_eq!(AttachmentKind::Audio.hook_type(), "audio");
        assert_eq!(AttachmentKind::Document.hook_type(), "document");
    }

    #[test]
    fn documents_are_admitted_after_normalisation() {
        assert!(mime_allowed("text/csv; charset=utf-8"));
        assert!(mime_allowed("TEXT/Plain"));
        assert!(mime_allowed(" application/pdf "));
        assert_eq!(normalize_mime("text/csv; charset=utf-8"), "text/csv");
        // The parameter is dropped before matching, so this is the PDF type, not a smuggled image.
        assert!(mime_allowed("application/pdf; image/png"));
        assert_eq!(
            attachment_kind("application/pdf"),
            Some(AttachmentKind::Document)
        );
    }

    #[test]
    fn active_content_and_near_miss_document_types_stay_refused() {
        for m in [
            "text/html",
            "image/svg+xml",
            "application/zip",
            "application/octet-stream",
            "text/javascript",
            "application/pdfx",
            "application/pdf+evil",
            "text/plainx",
            "text/*",
            "application/*",
            "application/vnd.openxmlformats-officedocument.wordprocessingml.documentx",
            "application/vnd.ms-excel",
        ] {
            assert!(!mime_allowed(m), "{m}");
            assert_eq!(attachment_kind(m), None, "{m}");
        }
    }

    #[test]
    fn the_ceiling_fits_inside_the_inline_content_ceiling() {
        // The compile-time assertion above already enforces this at
        // build time; this test exists so a future accidental relaxation
        // of that assertion into a non-fatal check is still caught at
        // runtime.
        let base64_len = MAX_ATTACHMENT_BYTES.div_ceil(3) * 4;
        assert!(base64_len + 64 * 1024 < crate::turn::hooks::MAX_INLINE_CONTENT_BYTES);
    }
}

#[cfg(test)]
mod config_tests {
    use super::*;

    #[tokio::test]
    async fn a_new_state_has_the_tier_off_and_two_large_permits() {
        let pool = sqlx::PgPool::connect_lazy("postgres://u:p@localhost/db").unwrap();
        let s = BlobState::new(pool);
        assert_eq!(s.large_max_bytes, MAX_ATTACHMENT_BYTES);
        assert_eq!(s.large_uploads.available_permits(), MAX_LARGE_UPLOADS);
        assert_eq!(MAX_LARGE_UPLOADS, 2);
        let s = s.with_large_attachment_max_bytes(8 * 1024 * 1024);
        assert_eq!(s.large_max_bytes, 8 * 1024 * 1024);
    }

    #[test]
    fn parse_large_attachment_max_bytes_defaults_to_the_inline_cap_and_bounds_the_range() {
        assert_eq!(parse_large_attachment_max_bytes(None).unwrap(), MAX_ATTACHMENT_BYTES, "unset = tier off");
        assert_eq!(parse_large_attachment_max_bytes(Some("5242880")).unwrap(), 5_242_880);
        assert_eq!(parse_large_attachment_max_bytes(Some(" 8388608 ")).unwrap(), 8_388_608);
        assert_eq!(parse_large_attachment_max_bytes(Some("67108864")).unwrap(), MAX_LARGE_ATTACHMENT_BYTES);
        let low = parse_large_attachment_max_bytes(Some("5242879")).unwrap_err().to_string();
        assert!(
            low.contains("KUBECLAW_LARGE_ATTACHMENT_MAX_BYTES=5242879 is below the minimum of 5242880 (the inline attachment cap; leave it unset to keep the large tier off)"),
            "{low}"
        );
        let high = parse_large_attachment_max_bytes(Some("67108865")).unwrap_err().to_string();
        assert!(high.contains("KUBECLAW_LARGE_ATTACHMENT_MAX_BYTES=67108865 is above the maximum of 67108864"), "{high}");
        for bad in ["abc", "", "-1", "5.5e6", "8 MiB"] {
            let e = parse_large_attachment_max_bytes(Some(bad)).unwrap_err().to_string();
            assert!(e.contains("KUBECLAW_LARGE_ATTACHMENT_MAX_BYTES") && e.contains("is not a number"), "{bad}: {e}");
        }
    }
}
