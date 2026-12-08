//! The Job-side task routes of the workload gateway (docs/specs/2026-10-30-v2-task-progress-and-output.md 4.2, 4.3).
//!
//! * `POST /v1/tasks/self/progress`: one short progress note for the Job's own task.
//! * `POST /v1/tasks/self/output?offset=<n>`: one chunk (at most 4 MiB) of the Job's final `text/plain` output.
//! * `POST /v1/tasks/self/output/finish`: assembles the chunks into one blob of the task's channel instance.
//!
//! Authority is the delegation's own `task_id` claim, never a path segment: a Job can touch only its own task. Admission is
//! `admit_self`, not `admit_caller` / `admit_session`: those are capability-service-only, and `admit_session`'s task branch answers a
//! missing or ended row with an audited `401 task_ended` where a Job needs the EMPTY `404` that tells it to stop reporting.

use super::error::Reason;
use super::permits::{self, Pool, PreAuthPermit};
use super::tasks::parse_progress;
use super::wire::read_capped_body_with;
use super::{authenticate, internal, refuse, task_claims_consistent, GatewayState};
use axum::body::Body;
use axum::extract::{RawQuery, State};
use axum::http::{header::CONTENT_TYPE, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use kubeclaw_broker::DelegationMode;
use kubeclaw_store::task::{self, ProgressOutcome, TaskId};
use kubeclaw_store::task_output::{self, FinishOutcome, StageOutcome, OUTPUT_CHUNK_MAX_BYTES};
use kubeclaw_store::{registry, PrincipalId};
use serde_json::{json, Value};
use std::sync::Arc;

/// One chunk's body read cap: 4 MiB plus headroom, so an exact-cap body is read whole (the router sets no `DefaultBodyLimit`: the
/// explicit cap of each handler IS the route's body limit).
pub const OUTPUT_READ_CAP_BYTES: usize = OUTPUT_CHUNK_MAX_BYTES + 1024;
/// `finish` expects no body; up to 1 KiB is read and ignored.
pub const FINISH_BODY_CAP_BYTES: usize = 1024;
/// Output uploads in flight (a chunk write from before its body is read to commit; a finish for its assembly). Never queued.
pub const OUTPUT_PERMITS: usize = 2;
/// Output uploads in flight for ONE task (C9-1): one Job cannot hold both global permits with two slow uploads.
pub const MAX_OUTPUT_UPLOADS_PER_TASK: usize = 1;

/// What a self handler answers besides a rendered `Reason`: the EMPTY 404, and the plain-JSON conflicts that carry a field the Job needs.
enum SelfRefusal {
    Reason(Reason),
    Empty404,
    Json(StatusCode, Value),
}

impl From<Reason> for SelfRefusal {
    fn from(r: Reason) -> Self {
        SelfRefusal::Reason(r)
    }
}

impl IntoResponse for SelfRefusal {
    fn into_response(self) -> Response {
        match self {
            SelfRefusal::Reason(r) => r.into_response(),
            SelfRefusal::Empty404 => StatusCode::NOT_FOUND.into_response(),
            SelfRefusal::Json(status, body) => {
                let outcome = if body["code"] == "already_finished" { "already_finished" } else { super::metrics::outcome_for_status(status.as_u16()) };
                let mut resp = (status, Json(body)).into_response();
                resp.extensions_mut().insert(super::metrics::GatewayOutcome(outcome));
                resp
            }
        }
    }
}

/// The admitted Job: its own task and the tool it runs.
struct SelfCaller {
    task: TaskId,
    tool: String,
    /// The route permit, taken once the Job token verified (keyed by its `tool:<name>` via) and held for the whole request.
    _route: super::permits::RoutePermit,
}

/// A deny row under the token's own signed task (`refuse`), then the rendered reason. A failed audit write fails closed as `Internal`.
async fn deny(state: &GatewayState, principal: PrincipalId, via: &str, resource: &str, reason: Reason) -> SelfRefusal {
    SelfRefusal::Reason(refuse(state, principal, via, resource, reason, None).await)
}

/// Spec 4.2, steps 1-5 after the in-flight permit. Nothing here reads a request body.
async fn admit_self(state: &GatewayState, headers: &HeaderMap, pre_auth: PreAuthPermit) -> Result<SelfCaller, SelfRefusal> {
    let claims = authenticate(state, headers).inspect_err(|r| {
        tracing::warn!(reason = r.code(), "gateway task self route refused before a verified principal");
    })?;
    let route = state.take_route(Pool::Other, &claims)?;
    drop(pre_auth);
    let principal = uuid::Uuid::parse_str(&claims.sub).map(PrincipalId).map_err(|_| Reason::BadToken)?;
    let task_id = claims.task_id.as_deref().and_then(|t| uuid::Uuid::parse_str(t).ok()).map(TaskId);
    let resource = format!("task:{}", task_id.map_or_else(|| "self".to_string(), |t| t.0.to_string()));
    // 2. token shape, in the documented order
    if claims.mode != DelegationMode::Task {
        return Err(deny(state, principal, &claims.via, &resource, Reason::WrongKind).await);
    }
    let Some(tool) = claims.via.strip_prefix("tool:").filter(|t| !t.is_empty()) else {
        return Err(deny(state, principal, &claims.via, &resource, Reason::ViaUnknown).await);
    };
    if claims.depth != 1 {
        return Err(deny(state, principal, &claims.via, &resource, Reason::WrongKind).await);
    }
    let Some(task_id) = task_id else {
        return Err(deny(state, principal, &claims.via, &resource, Reason::BadToken).await);
    };
    // 3. the principal
    if !task::principal_is_active(&state.pool, principal).await.map_err(internal("gateway task self principal read failed"))? {
        return Err(deny(state, principal, &claims.via, &resource, Reason::PrincipalDisabled).await);
    }
    // 4. the live row: the empty 404 (no body, no audit row) for anything that is not this Job's own running task
    let live = task::running_task(&state.pool, task_id).await.map_err(internal("gateway task self row read failed"))?;
    match live {
        Some(row) if row.source == "job" && task_claims_consistent(&row, principal, &claims) => {}
        // Anything else, a subagent run's task included (it has no Job and no self route: task-mode tokens are never minted for it), is
        // the empty 404; the explicit agent refusal lives in `admit_session`.
        _ => return Err(SelfRefusal::Empty404),
    }
    // 5. the LIVE manifest: narrowing `reporting` stops the next call; a re-registration never cancels the task
    let manifest = registry::get_tool(&state.pool, tool).await.map_err(internal("gateway task self manifest read failed"))?;
    let Some(manifest) = manifest else {
        return Err(deny(state, principal, &claims.via, &resource, Reason::ViaUnknown).await);
    };
    if !manifest.background.is_some_and(|b| b.reporting) {
        return Err(deny(state, principal, &claims.via, &resource, Reason::NotDeclared).await);
    }
    Ok(SelfCaller { task: task_id, tool: tool.to_string(), _route: route })
}

pub(crate) async fn progress_handler(State(state): State<Arc<GatewayState>>, headers: HeaderMap, body: Body) -> Response {
    match progress_run(&state, headers, body).await {
        Ok(resp) => resp,
        Err(refusal) => refusal.into_response(),
    }
}

async fn progress_run(state: &Arc<GatewayState>, headers: HeaderMap, body: Body) -> Result<Response, SelfRefusal> {
    let pre_auth = state.take_pre_auth()?;
    let caller = admit_self(state, &headers, pre_auth).await?;
    let bytes = read_capped_body_with(state, &headers, body, super::tasks::PROGRESS_BODY_CAP_BYTES).await?;
    let note = parse_progress(&bytes)?;
    let outcome = task::record_progress(&state.pool, "job", &caller.tool, &task::job_external_id(caller.task.0), &note)
        .await
        .map_err(internal("gateway task self progress failed"))?;
    match outcome {
        ProgressOutcome::Recorded(row) => Ok(Json(json!({"status": "recorded", "task_id": row.id.0.to_string()})).into_response()),
        ProgressOutcome::RateLimited { retry_after_secs } => Err(Reason::TaskProgressRateLimited { retry_after_secs }.into()),
        // the row ended between admission and the write: the Job should stop reporting
        ProgressOutcome::NotRunning | ProgressOutcome::NotFound => Err(SelfRefusal::Empty404),
    }
}

/// The `offset` query value: exactly one `offset=` key whose value is 1 to 18 ASCII digits (Ruling 7). Other keys are ignored.
pub fn parse_offset(raw: Option<&str>) -> Result<i64, Reason> {
    const BAD: &str = "invalid_request_error: offset must be 1 to 18 decimal digits";
    let mut found: Option<&str> = None;
    for pair in raw.unwrap_or("").split('&') {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        if key == "offset" && found.replace(value).is_some() {
            return Err(Reason::InvalidRequest(BAD));
        }
    }
    let value = found.ok_or(Reason::InvalidRequest(BAD))?;
    if value.is_empty() || value.len() > 18 || !value.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Reason::InvalidRequest(BAD));
    }
    value.parse::<i64>().map_err(|_| Reason::InvalidRequest(BAD))
}

/// `text/plain` with a charset that is absent or `utf-8` (any case, optionally quoted); other parameters are ignored.
pub fn content_type_ok(headers: &HeaderMap) -> bool {
    let Some(ct) = headers.get(CONTENT_TYPE).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let mut parts = ct.split(';');
    if !parts.next().is_some_and(|m| m.trim().eq_ignore_ascii_case("text/plain")) {
        return false;
    }
    let mut charsets = 0;
    for p in parts {
        if let Some((k, v)) = p.split_once('=') {
            if k.trim().eq_ignore_ascii_case("charset") {
                charsets += 1;
                if !v.trim().trim_matches('"').eq_ignore_ascii_case("utf-8") {
                    return false;
                }
            }
        }
    }
    charsets <= 1
}

/// The per-task count first, then the global pool: a capped task never occupies a global slot, not even for an instant.
fn take_output_permit(state: &GatewayState, task: TaskId) -> Result<(permits::CapabilityPermit, tokio::sync::OwnedSemaphorePermit), Reason> {
    let per_task = state.output_per_task.take(&task.0.to_string()).map_err(|_| Reason::OutputBusy)?;
    let global = state.output_permits.clone().try_acquire_owned().map_err(|_| Reason::OutputBusy)?;
    Ok((per_task, global))
}

pub(crate) async fn output_handler(
    State(state): State<Arc<GatewayState>>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
    body: Body,
) -> Response {
    match output_run(&state, query, headers, body).await {
        Ok(resp) => resp,
        Err(refusal) => refusal.into_response(),
    }
}

async fn output_run(
    state: &Arc<GatewayState>,
    query: Option<String>,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, SelfRefusal> {
    let pre_auth = state.take_pre_auth()?;
    let caller = admit_self(state, &headers, pre_auth).await?;
    // Before the body is read: none free is 503 + Retry-After, never queued.
    let _output_permit = take_output_permit(state, caller.task)?;
    if !content_type_ok(&headers) {
        return Err(Reason::InvalidRequest("invalid_request_error: content-type must be text/plain with no charset or charset=utf-8").into());
    }
    let offset = parse_offset(query.as_deref())?;
    let bytes = read_capped_body_with(state, &headers, body, OUTPUT_READ_CAP_BYTES).await?;
    if bytes.len() > OUTPUT_CHUNK_MAX_BYTES {
        return Err(Reason::BodyTooLarge.into());
    }
    if bytes.is_empty() {
        return Err(Reason::InvalidRequest("invalid_request_error: the chunk body is empty").into());
    }
    let cap = i64::try_from(state.task_output_max_bytes).unwrap_or(i64::MAX);
    let outcome = task_output::stage_chunk(&state.pool, caller.task, offset, &bytes, cap)
        .await
        .map_err(internal("gateway task self output chunk failed"))?;
    match outcome {
        StageOutcome::Staged { size } => Ok(Json(json!({"status": "staged", "task_id": caller.task.0.to_string(), "size": size})).into_response()),
        StageOutcome::NotRunning => Err(SelfRefusal::Empty404),
        StageOutcome::AlreadyFinished => Err(SelfRefusal::Json(StatusCode::CONFLICT, json!({"code": "already_finished"}))),
        StageOutcome::OffsetMismatch { size } => {
            Err(SelfRefusal::Json(StatusCode::CONFLICT, json!({"code": "offset_mismatch", "size": size})))
        }
        StageOutcome::TooLarge => Err(Reason::OutputTooLarge.into()),
    }
}

pub(crate) async fn finish_handler(State(state): State<Arc<GatewayState>>, headers: HeaderMap, body: Body) -> Response {
    match finish_run(&state, headers, body).await {
        Ok(resp) => resp,
        Err(refusal) => refusal.into_response(),
    }
}

async fn finish_run(state: &Arc<GatewayState>, headers: HeaderMap, body: Body) -> Result<Response, SelfRefusal> {
    let pre_auth = state.take_pre_auth()?;
    let caller = admit_self(state, &headers, pre_auth).await?;
    let _output_permit = take_output_permit(state, caller.task)?;
    read_capped_body_with(state, &headers, body, FINISH_BODY_CAP_BYTES).await?; // read and ignored
    match task_output::finish_output(&state.pool, caller.task).await {
        Ok(FinishOutcome::Finished { size, sha256 }) => Ok(Json(
            json!({"status": "finished", "task_id": caller.task.0.to_string(), "size": size, "sha256": sha256}),
        )
        .into_response()),
        Ok(FinishOutcome::NotRunning) => Err(SelfRefusal::Empty404),
        Ok(FinishOutcome::AlreadyFinished) => Err(SelfRefusal::Json(StatusCode::CONFLICT, json!({"code": "already_finished"}))),
        Ok(FinishOutcome::Empty) => Err(SelfRefusal::Json(StatusCode::BAD_REQUEST, json!({"code": "empty_output"}))),
        Ok(FinishOutcome::NotUtf8) => Err(SelfRefusal::Json(StatusCode::BAD_REQUEST, json!({"code": "output_not_utf8"}))),
        Err(e) => {
            // The chunk rows do not add up (or the database failed): 500, nothing changed (the transaction rolled back).
            tracing::warn!(task = %caller.task.0, error = ?e, "finishing a task output failed");
            Err(Reason::Internal.into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::{header::CONTENT_TYPE, HeaderMap, HeaderValue};

    fn offset(q: Option<&str>) -> Result<i64, Reason> {
        parse_offset(q)
    }

    #[test]
    fn parse_offset_accepts_one_to_eighteen_digits_and_nothing_else() {
        assert_eq!(offset(Some("offset=0")), Ok(0));
        assert_eq!(offset(Some("offset=4194304")), Ok(4_194_304));
        assert_eq!(offset(Some("offset=0007")), Ok(7), "leading zeros are digits");
        assert_eq!(offset(Some("offset=999999999999999999")), Ok(999_999_999_999_999_999), "18 digits");
        assert_eq!(offset(Some("x=1&offset=5&y=2")), Ok(5), "other keys are ignored");
        for bad in [
            None,
            Some(""),
            Some("offset"),
            Some("offset="),
            Some("offset=+5"),
            Some("offset=-1"),
            Some("offset=%30"),
            Some("offset= 5"),
            Some("offset=5 "),
            Some("offset=1.5"),
            Some("offset=0x10"),
            Some("offset=1000000000000000000"), // 19 digits
            Some("offset=0&offset=5"),
            Some("offset=5&offset=5"),
            Some("Offset=5"),
            Some("xoffset=5"),
            Some("offset=\u{663}"), // Arabic-Indic digit
        ] {
            assert!(matches!(offset(bad), Err(Reason::InvalidRequest(_))), "{bad:?}");
        }
    }

    fn ct(v: Option<&str>) -> bool {
        let mut h = HeaderMap::new();
        if let Some(v) = v {
            h.insert(CONTENT_TYPE, HeaderValue::from_str(v).unwrap());
        }
        content_type_ok(&h)
    }

    #[test]
    fn content_type_is_text_plain_with_an_absent_or_utf8_charset_case_insensitively() {
        for ok in [
            "text/plain",
            "TEXT/PLAIN",
            "text/plain; charset=utf-8",
            "text/plain;charset=UTF-8",
            "text/plain; charset=\"utf-8\"",
            "Text/Plain ; Charset = Utf-8",
            "text/plain; format=flowed",
        ] {
            assert!(ct(Some(ok)), "{ok}");
        }
        for bad in [
            None,
            Some(""),
            Some("text/html"),
            Some("application/json"),
            Some("application/octet-stream"),
            Some("text/plain; charset=latin1"),
            Some("text/plain; charset=utf8"),
            Some("text/plain; charset="),
            Some("text/plainx"),
            Some("xtext/plain"),
            Some("text/plain; charset=utf-8; charset=latin1"),
        ] {
            assert!(!ct(bad), "{bad:?}");
        }
    }

    // P8: there is deliberately no test that asserts the limit constants equal themselves. The numbers are pinned where they act:
    // 4 MiB accepted / 4 MiB + 1 and 4 MiB + 2048 refused (`the_chunk_bodies_at_the_limit...`), 1 KiB / 1 KiB + 1 on finish
    // (`finish_reads_and_ignores_a_body_up_to_1_kib...`), and two permits by `exhausted_output_permits...`; docs/INSTALL.md quotes them
    // and the Task 8 docs pin checks the quoted numbers.
}
