//! The task routes of the workload gateway (docs/specs/2026-10-06-v2-background-tasks.md §7).
//!
//! * `POST /v1/tasks/:external_id/complete`: the capability pushes a task's result.
//! * `POST /v1/tasks/:external_id/delegation`: the capability mints a task-mode delegation (§8) so its
//!   background LLM calls run as the ORIGINAL user.
//! * `POST /v1/tasks/:external_id/progress`: the capability reports one short free-text progress note on a running
//!   task (docs/specs/2026-10-24-v2-tool-grants-and-task-progress.md 4.5).
//!
//! All authenticate with the capability's SERVICE-mode delegation. Authority is a lookup KEY, not a check:
//! the row is looked up by `(the token's capability, external_key)`, so another capability's id and an
//! unknown id take the same code path to the same empty 404 (no probing). Refusals reuse the gateway's
//! `Reason`s in the Anthropic shape (spec R1).

use super::error::Reason;
use super::permits::Pool;
use super::wire::{has_duplicate_top_level_key, read_capped_body_with};
use super::{admit_session, authenticate, internal, refuse, GatewayState, BODY_CAP_BYTES};
use crate::turn::rich;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{header::CACHE_CONTROL, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, Utc};
use kubeclaw_broker::{DelegationClaims, DelegationMode};
use kubeclaw_store::task::{self, CompleteOutcome, ProgressOutcome};
use kubeclaw_store::{registry, PrincipalId};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;

/// Body cap of `complete`: 16 MiB decoded base64 plus JSON overhead (spec R17).
pub const COMPLETE_BODY_CAP_BYTES: usize = 24 * 1024 * 1024;
/// Body cap of `progress`: the note is at most 200 characters, so 4 KiB is generous (G7, G21: `<= 4096` accepted).
pub const PROGRESS_BODY_CAP_BYTES: usize = 4 * 1024;
/// Completions in flight at once (a fifth is `429 concurrency_cap`, which the capability retries).
pub const MAX_CONCURRENT_COMPLETIONS: usize = 4;
/// Completions in flight per calling capability (C9-1): one capability cannot hold every global permit by trickling bodies.
pub const MAX_COMPLETIONS_PER_CALLER: usize = 2;
/// A task delegation never lives longer than this (and never past the task's deadline).
pub const TASK_DELEGATION_MAX_TTL: Duration = Duration::from_secs(15 * 60);

/// Safety margin under the deadline: the token's whole-second `exp` is the FLOOR of the mint's OWN clock read,
/// a few microseconds after this function's, so without a margin `exp` could land a second past the deadline.
pub const TASK_DELEGATION_MARGIN: Duration = Duration::from_millis(50);

/// `min(15 min, deadline − now − margin)` at sub-second precision. `None` when nothing is left (at, near or
/// after the deadline): the caller refuses with `task_not_running`.
pub fn task_delegation_ttl(now: DateTime<Utc>, deadline: DateTime<Utc>) -> Option<Duration> {
    let left = (deadline - now).to_std().ok()?;
    let ttl = left
        .saturating_sub(TASK_DELEGATION_MARGIN)
        .min(TASK_DELEGATION_MAX_TTL);
    (!ttl.is_zero()).then_some(ttl)
}

/// Probe-audit buckets kept at most (a bound on the map; the keys are capability names that passed the live
/// manifest check, so it is only reached by a registry with this many capabilities).
const PROBE_LIMITER_MAX_KEYS: usize = 1024;
/// One probe row per capability per this long (spec R9).
const PROBE_AUDIT_INTERVAL: Duration = Duration::from_secs(60);

/// In-memory, atomic "one audit row per capability per minute" gate for the empty 404 (spec R9, risk 195).
/// No database read: an attacker-chosen id costs a mutex, not a scan of `authz_audit`.
#[derive(Default)]
pub struct ProbeLimiter {
    last: std::sync::Mutex<std::collections::HashMap<String, std::time::Instant>>,
}

impl ProbeLimiter {
    /// `true` for the caller that may write the row for `capability` at `now` (it takes the slot atomically).
    pub fn try_take(&self, capability: &str, now: std::time::Instant) -> bool {
        let mut last = self.last.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(t) = last.get(capability) {
            if now.saturating_duration_since(*t) < PROBE_AUDIT_INTERVAL {
                return false;
            }
        }
        if last.len() >= PROBE_LIMITER_MAX_KEYS && !last.contains_key(capability) {
            last.retain(|_, t| now.saturating_duration_since(*t) < PROBE_AUDIT_INTERVAL);
            if last.len() >= PROBE_LIMITER_MAX_KEYS {
                return false;
            }
        }
        last.insert(capability.to_string(), now);
        true
    }

    /// Gives the slot back (the row could not be written, so the next probe may try again).
    pub fn release(&self, capability: &str) {
        self.last
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(capability);
    }
}

/// What a handler answers besides a rendered `Reason`: the EMPTY 404.
pub(super) enum Refusal {
    Reason(Reason),
    NotFound,
}

impl From<Reason> for Refusal {
    fn from(r: Reason) -> Self {
        Refusal::Reason(r)
    }
}

impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        match self {
            Refusal::Reason(r) => r.into_response(),
            Refusal::NotFound => StatusCode::NOT_FOUND.into_response(),
        }
    }
}

struct Completion {
    content: Value,
    is_error: bool,
}

/// Spec §7.2 validation, in memory, before any database work.
fn parse_completion(body: &[u8]) -> Result<Completion, Reason> {
    // Parser differential: a repeated (or case-folded repeated) key must not decide differently here and there.
    if has_duplicate_top_level_key(body) {
        return Err(Reason::InvalidRequest(
            "invalid_request_error: duplicate keys in the request body",
        ));
    }
    let mut v: Value = serde_json::from_slice(body)
        .map_err(|_| Reason::InvalidRequest("invalid_request_error: body is not valid JSON"))?;
    let obj = v.as_object_mut().ok_or(Reason::InvalidRequest(
        "invalid_request_error: body must be a JSON object",
    ))?;
    // Moved out of the owned map (no copy of a possibly 16 MiB value).
    let is_error_value = obj.get("isError").cloned();
    let content = obj
        .remove("content")
        .filter(Value::is_array)
        .ok_or(Reason::InvalidRequest(
            "invalid_request_error: content must be an array",
        ))?;
    // `isError` is never coerced either way: a non-boolean is a malformed request.
    let is_error = match is_error_value {
        None => false,
        Some(Value::Bool(b)) => b,
        Some(_) => {
            return Err(Reason::InvalidRequest(
                "invalid_request_error: isError must be a boolean",
            ))
        }
    };
    let blocks = content.as_array().map(Vec::as_slice).unwrap_or_default();
    if rich::estimated_result_bytes(blocks) > rich::MAX_RESULT_DECODED_BYTES {
        return Err(Reason::BodyTooLarge);
    }
    Ok(Completion { content, is_error })
}

pub(super) struct Caller {
    pub(super) principal: PrincipalId,
    pub(super) capability: String,
}

/// What the cheap, in-memory checks of §7.1 step 6 establish about the caller.
pub(super) struct Identity {
    principal: PrincipalId,
    capability: String,
    /// The audit bucket of every refusal before the task row is found.
    resource: String,
}

/// First admission step of a capability's service token, shared by the routes that capabilities call: one indexed
/// service-principal read, then the audited refusal. The token must be `mode: service`, its `via` a `capability:<name>`,
/// `depth == 1` and its `sub` that capability's own service principal. Refusals are audited under `<bucket>:<capability>`.
/// Runs BEFORE the completion permit and the 24 MiB body read, so a token every capability already holds (a turn token) can
/// never occupy a completion slot.
pub(super) async fn check_kind_and_via(
    state: &GatewayState,
    claims: &DelegationClaims,
    bucket: &str,
) -> Result<Identity, Reason> {
    let resource = format!(
        "{bucket}:{}",
        claims
            .via
            .strip_prefix("capability:")
            .unwrap_or(&claims.via)
    );
    let principal = uuid::Uuid::parse_str(&claims.sub)
        .map(PrincipalId)
        .map_err(|_| Reason::BadToken)?;
    if claims.mode != DelegationMode::Service {
        return Err(refuse(state, principal, &claims.via, &resource, Reason::WrongKind, None).await);
    }
    let Some(capability) = claims
        .via
        .strip_prefix("capability:")
        .filter(|c| !c.is_empty())
        .map(str::to_string)
    else {
        return Err(refuse(state, principal, &claims.via, &resource, Reason::ViaUnknown, None).await);
    };
    // C9-3: the capability's OWN service token only: depth 1 (never a nested child) and `sub` = `svc:<via>`. A child token minted
    // for a callee carries the CALLER's `sub` and epoch, so it must not act as the callee's service identity.
    let own = kubeclaw_store::identity::service_principal_id(&state.pool, &capability)
        .await
        .map_err(internal("gateway task service principal lookup failed"))?;
    if claims.depth != 1 || own != Some(principal.0) {
        return Err(refuse(state, principal, &claims.via, &resource, Reason::WrongKind, None).await);
    }
    Ok(Identity {
        principal,
        capability,
        resource,
    })
}

/// Second admission step (after `check_kind_and_via`): the service principal, the capability's LIVE manifest and the
/// `uses` flag the route needs (picked by the caller's `declares` closure). Every refusal after a verified `sub` writes the
/// deny row (`refuse`) under the CALLER's own bucket `<bucket>:<capability>`: the route's target is not found yet and may be
/// attacker-chosen, so nothing here may be written into another resource's trail.
pub(super) async fn admit_caller(
    state: &GatewayState,
    claims: &DelegationClaims,
    id: Identity,
    declared: fn(&registry::Uses) -> bool,
) -> Result<Caller, Reason> {
    let Identity {
        principal,
        capability,
        resource,
    } = id;
    admit_session(state, claims, &resource, false).await?;
    let manifest = registry::get_capability(&state.pool, &capability)
        .await
        .map_err(internal("gateway task manifest read failed"))?;
    let Some(manifest) = manifest else {
        return Err(refuse(state, principal, &claims.via, &resource, Reason::ViaUnknown, None).await);
    };
    if !declared(&manifest.uses) {
        return Err(refuse(
            state,
            principal,
            &claims.via,
            &resource,
            Reason::NotDeclared,
            None,
        )
        .await);
    }
    Ok(Caller {
        principal,
        capability,
    })
}

/// The empty 404 of an unknown or foreign id. The probe is audited under the CALLER's own bucket
/// `task-probe:<capability>`, never under `task:<id>` (a capability must not be able to write into another
/// task's trail by choosing its id), and at most one row per capability per minute (spec R9), decided by an
/// in-memory limiter (no audit-table read per probe). If the write cannot be made the request fails closed as
/// `Internal` (like every other refusal) and the slot is released.
pub(super) async fn not_found(state: &GatewayState, claims: &DelegationClaims, caller: &Caller) -> Refusal {
    if !state
        .probe_limiter
        .try_take(&caller.capability, std::time::Instant::now())
    {
        return Refusal::NotFound;
    }
    let r = refuse(
        state,
        caller.principal,
        &claims.via,
        &format!("task-probe:{}", caller.capability),
        Reason::NotFound,
        None,
    )
    .await;
    if r == Reason::Internal {
        state.probe_limiter.release(&caller.capability);
        Refusal::Reason(Reason::Internal)
    } else {
        Refusal::NotFound
    }
}

pub(super) fn check_id(external_id: &str) -> Result<(), Reason> {
    if task::valid_external_id(external_id) {
        Ok(())
    } else {
        Err(Reason::InvalidRequest(
            "invalid_request_error: external_id is malformed",
        ))
    }
}

pub(crate) async fn complete_handler(
    State(state): State<Arc<GatewayState>>,
    Path(external_id): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    match complete_run(&state, &external_id, headers, body).await {
        Ok(resp) => resp,
        Err(refusal) => refusal.into_response(),
    }
}

async fn complete_run(
    state: &Arc<GatewayState>,
    external_id: &str,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, Refusal> {
    // 1. The pre-auth permit (cheap: no body is read while it is held without authentication).
    let pre_auth = state.take_pre_auth()?;
    // 2. Authentication (header-only crypto) and the path value, BEFORE the scarce completion permit and the
    // 24 MiB body read: an unauthenticated peer must never hold a completion permit or force a body read.
    let claims = authenticate(state, &headers).inspect_err(|r| {
        tracing::warn!(
            reason = r.code(),
            "gateway task completion refused before a verified principal"
        );
    })?;
    let _permit = state.take_route(Pool::Other, &claims)?;
    drop(pre_auth);
    check_id(external_id)?;
    // Kind and `via` (cheap, audited): still before the scarce completion permit and the body read.
    let identity = check_kind_and_via(state, &claims, "task-probe").await?;
    // 3. Authority and the task row BEFORE any permit: a capability with no such task holds nothing (C9-1).
    let caller = admit_caller(state, &claims, identity, |u| u.tasks).await?;
    // An erased row answers like an unknown id on every task route (the read, the extension and these three).
    let found = task::find_by_external_id(&state.pool, "capability", &caller.capability, external_id)
        .await
        .map_err(internal("gateway task lookup failed"))?;
    if found.is_none_or(|row| crate::task::cap_notice::is_erased(&row)) {
        return Err(not_found(state, &claims, &caller).await);
    }
    // 4. The per-caller count, then the completion semaphore (R17), then the body under the slowloris deadline.
    let _per_caller = state.completion_per_caller.take(&claims.via)?;
    let _completion = state
        .completion_permits
        .clone()
        .try_acquire_owned()
        .map_err(|_| Reason::ConcurrencyCap)?;
    let bytes = read_capped_body_with(state, &headers, body, COMPLETE_BODY_CAP_BYTES).await?;
    let completion = parse_completion(&bytes)?;
    // 5. The durable write, then the answer. A database failure is a 500: never a 404 or a 409.
    // The rules select by the model-visible tool name; a failed read of it fails the completion (500), never stores unfiltered.
    let writer = crate::task::store_result::Writer::capability(&state.pool, &caller.capability, external_id)
        .await
        .map_err(internal("gateway task completion failed"))?;
    let prepared = crate::task::store_result::prepare(&state.output_rules(), &writer, &completion.content, completion.is_error)
        .await
        .map_err(internal("gateway task completion failed"))?;
    let outcome = crate::task::store_result::complete(&state.pool, &writer, &prepared, None)
        .await
        .map_err(internal("gateway task completion failed"))?;
    match outcome {
        CompleteOutcome::Completed(row) => {
            crate::task::audit_task(
                &state.pool,
                &row,
                "allow",
                &format!("task completed by capability {}", row.capability),
            )
            .await;
            if let Some(hub) = state.activity() {
                crate::task::report_task_settled(hub, &row);
            }
            Ok((
                StatusCode::ACCEPTED,
                Json(json!({"status": "accepted", "task_id": row.id.0.to_string()})),
            )
                .into_response())
        }
        CompleteOutcome::AlreadyCompleted(row) => Ok(Json(
            json!({"status": "already_completed", "task_id": row.id.0.to_string()}),
        )
        .into_response()),
        CompleteOutcome::NotRunning => Err(Reason::TaskNotRunning.into()),
        CompleteOutcome::NotFound => Err(not_found(state, &claims, &caller).await),
    }
}

/// Spec 4.5 validation, in memory, before any database access: the trimmed note, which must satisfy the description rule.
/// Error order (plan ruling 12): not JSON, not an object, duplicate top-level key, then the note itself.
pub(super) fn parse_progress(body: &[u8]) -> Result<String, Reason> {
    // Order mirrors `messages.rs`, NOT `parse_completion`: `has_duplicate_top_level_key` returns true for non-JSON and for
    // non-objects (it fails to deserialize them as a map), so it must run only after both have been ruled out, or the
    // "not valid JSON" / "must be a JSON object" texts would be unreachable.
    let v: Value = serde_json::from_slice(body)
        .map_err(|_| Reason::InvalidRequest("invalid_request_error: body is not valid JSON"))?;
    let obj = v.as_object().ok_or(Reason::InvalidRequest(
        "invalid_request_error: body must be a JSON object",
    ))?;
    // Parser differential: a repeated (or case-folded repeated) key must not decide differently here and there.
    if has_duplicate_top_level_key(body) {
        return Err(Reason::InvalidRequest(
            "invalid_request_error: duplicate keys in the request body",
        ));
    }
    let note = obj
        .get("note")
        .and_then(Value::as_str)
        .ok_or(Reason::InvalidRequest(
            "invalid_request_error: note must be a string",
        ))?
        .trim();
    if !task::valid_description(note) {
        return Err(Reason::InvalidRequest(
            "invalid_request_error: note must be 1 to 200 characters with no control characters",
        ));
    }
    Ok(note.to_string())
}

pub(crate) async fn progress_handler(
    State(state): State<Arc<GatewayState>>,
    Path(external_id): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    match progress_run(&state, &external_id, headers, body).await {
        Ok(resp) => resp,
        Err(refusal) => refusal.into_response(),
    }
}

/// The `complete` pipeline with a 4 KiB body cap and no completion permit (the body is tiny). A missing or bad token is
/// refused before the body is read.
async fn progress_run(
    state: &Arc<GatewayState>,
    external_id: &str,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, Refusal> {
    let pre_auth = state.take_pre_auth()?;
    let claims = authenticate(state, &headers).inspect_err(|r| {
        tracing::warn!(
            reason = r.code(),
            "gateway task progress refused before a verified principal"
        );
    })?;
    let _permit = state.take_route(Pool::Other, &claims)?;
    drop(pre_auth);
    check_id(external_id)?;
    let identity = check_kind_and_via(state, &claims, "task-probe").await?;
    let bytes = read_capped_body_with(state, &headers, body, PROGRESS_BODY_CAP_BYTES).await?;
    let note = parse_progress(&bytes)?;
    let caller = admit_caller(state, &claims, identity, |u| u.tasks).await?;
    // An erased row answers like an unknown id (one extra read; the write below still decides everything else).
    let found = task::find_by_external_id(&state.pool, "capability", &caller.capability, external_id)
        .await
        .map_err(internal("gateway task lookup failed"))?;
    if found.is_none_or(|row| crate::task::cap_notice::is_erased(&row)) {
        return Err(not_found(state, &claims, &caller).await);
    }
    // The durable write, then the answer. A database failure is a 500: never a 404 or a 409. No audit row per update (G7).
    let outcome = task::record_progress(
        &state.pool,
        "capability",
        &caller.capability,
        external_id,
        &note,
    )
    .await
    .map_err(internal("gateway task progress failed"))?;
    match outcome {
        ProgressOutcome::Recorded(row) => Ok(Json(
            json!({"status": "recorded", "task_id": row.id.0.to_string()}),
        )
        .into_response()),
        ProgressOutcome::RateLimited { retry_after_secs } => {
            Err(Reason::TaskProgressRateLimited { retry_after_secs }.into())
        }
        ProgressOutcome::NotRunning => Err(Reason::TaskNotRunning.into()),
        ProgressOutcome::NotFound => Err(not_found(state, &claims, &caller).await),
    }
}

pub(crate) async fn delegation_handler(
    State(state): State<Arc<GatewayState>>,
    Path(external_id): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    match delegation_run(&state, &external_id, headers, body).await {
        Ok(resp) => resp,
        Err(refusal) => refusal.into_response(),
    }
}

async fn delegation_run(
    state: &Arc<GatewayState>,
    external_id: &str,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, Refusal> {
    let pre_auth = state.take_pre_auth()?;
    let claims = authenticate(state, &headers).inspect_err(|r| {
        tracing::warn!(
            reason = r.code(),
            "gateway task delegation refused before a verified principal"
        );
    })?;
    let _permit = state.take_route(Pool::Other, &claims)?;
    drop(pre_auth);
    check_id(external_id)?;
    let identity = check_kind_and_via(state, &claims, "task-probe").await?;
    // The body is read (slowloris deadline, normal cap) and ignored, only for an authenticated caller.
    let _ = read_capped_body_with(state, &headers, body, BODY_CAP_BYTES).await?;
    let caller = admit_caller(state, &claims, identity, |u| u.tasks).await?;
    let Some(row) =
        task::find_by_external_id(&state.pool, "capability", &caller.capability, external_id)
            .await
            .map_err(internal("gateway task lookup failed"))?
    else {
        return Err(not_found(state, &claims, &caller).await);
    };
    if crate::task::cap_notice::is_erased(&row) {
        return Err(not_found(state, &claims, &caller).await);
    }
    // Refused unless the task is LIVE (running, before its deadline): the same statement admission uses.
    let live = task::running_task(&state.pool, row.id)
        .await
        .map_err(internal("gateway task liveness failed"))?
        .ok_or(Reason::TaskNotRunning)?;
    let ttl = task_delegation_ttl(Utc::now(), live.deadline_at).ok_or(Reason::TaskNotRunning)?;
    // C9-3: the epoch is the capability's service principal's CURRENT one (read here, never the caller's claim), so a later rotation of
    // `svc:<capability>` refuses this delegation at admission.
    let svc_epoch = task::service_principal_state(&state.pool, &caller.capability)
        .await
        .map_err(internal("gateway task service principal read failed"))?
        .map(|(_, epoch)| epoch)
        .ok_or(Reason::PrincipalDisabled)?;
    let token = state
        .keyring
        .mint_delegation(
            // A budgeted capability task is the root of its tree: its own token is counted against it.
            &DelegationClaims { tree: live.budgeted.then(|| live.id.0.to_string()), cid: None,
                agent_run: None,
                // A guard's own service token -> task delegation must not reset its hop chain (C8).
                guard_hops: claims.guard_hops,
                sub: live.principal.0.to_string(),
                via: format!("capability:{}", live.capability),
                mode: DelegationMode::Task,
                turn_id: None,
                channel_instance: Some(live.channel_instance.clone()),
                conversation_ref: Some(live.conversation_ref.clone()),
                depth: 1,
                epoch: Some(svc_epoch),
                task_id: Some(live.id.0.to_string()),
                // unscoped: the capability task's own delegation
                scope: kubeclaw_broker::ScopeClaim::Unscoped,
            },
            ttl,
        )
        .map_err(internal("minting a task delegation failed"))?;
    crate::task::audit_task(&state.pool, &row, "allow", "task delegation minted").await;
    let (budget, spent) = crate::task_budget::views(
        kubeclaw_store::task_budget::TaskBudgetValues { tokens: live.budget_tokens, cost_microusd: live.budget_cost_microusd },
        live.spent_tokens,
        live.spent_cost_microusd,
    );
    // (never log `token` -- a bearer credential.)
    Ok((
        [(CACHE_CONTROL, "no-store")],
        Json(json!({
            "delegation": token,
            "expires_in_seconds": ttl.as_secs(),
            "deadline_at": live.deadline_at.to_rfc3339(),
            "budget": budget,
            "spent": spent,
        })),
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn the_delegation_ttl_is_the_shorter_of_fifteen_minutes_and_the_time_left() {
        let now = Utc.with_ymd_and_hms(2026, 10, 6, 12, 0, 0).unwrap();
        let ms = |n: i64| now + chrono::Duration::milliseconds(n);
        assert_eq!(
            task_delegation_ttl(now, ms(86_400_000)),
            Some(Duration::from_secs(900)),
            "far deadline: 15 min"
        );
        assert_eq!(
            task_delegation_ttl(now, ms(900_000)),
            Some(Duration::from_millis(899_950)),
            "the margin is taken off"
        );
        assert_eq!(
            task_delegation_ttl(now, ms(3_000)),
            Some(Duration::from_millis(2_950)),
            "clamped to the deadline (mutation 4)"
        );
        assert_eq!(
            task_delegation_ttl(now, ms(250)),
            Some(Duration::from_millis(200)),
            "sub-second precision is kept"
        );
        assert_eq!(
            task_delegation_ttl(now, ms(30)),
            None,
            "inside the margin: refused"
        );
        assert_eq!(
            task_delegation_ttl(now, now),
            None,
            "at the deadline: refused"
        );
        assert_eq!(
            task_delegation_ttl(now, ms(-1_000)),
            None,
            "past the deadline: refused"
        );
    }

    #[test]
    fn the_probe_limiter_admits_one_row_per_capability_per_minute_and_is_bounded() {
        use std::time::Instant;
        let l = ProbeLimiter::default();
        let t0 = Instant::now();
        assert!(l.try_take("a", t0), "first probe writes");
        assert!(
            !l.try_take("a", t0 + Duration::from_secs(59)),
            "same minute"
        );
        assert!(l.try_take("b", t0), "another capability has its own slot");
        assert!(
            l.try_take("a", t0 + Duration::from_secs(60)),
            "a minute later"
        );
        l.release("a");
        assert!(
            l.try_take("a", t0 + Duration::from_secs(61)),
            "released slot is free"
        );
        // Bounded: a full map of live slots refuses a new key (no row) instead of growing.
        let l = ProbeLimiter::default();
        for i in 0..PROBE_LIMITER_MAX_KEYS {
            assert!(l.try_take(&format!("c{i}"), t0));
        }
        assert!(!l.try_take("extra", t0), "full: no growth");
        assert!(
            l.try_take("extra", t0 + Duration::from_secs(61)),
            "expired slots are pruned"
        );
        assert!(l.last.lock().unwrap().len() <= PROBE_LIMITER_MAX_KEYS);
    }

    fn err(body: &str) -> Reason {
        parse_completion(body.as_bytes())
            .err()
            .expect("must be refused")
    }

    #[test]
    fn the_completion_body_is_validated_strictly_each_with_the_good_body_as_control() {
        assert!(
            parse_completion(br#"{"content":[{"type":"text","text":"x"}],"isError":false}"#)
                .is_ok()
        );
        let ok = parse_completion(br#"{"content":[]}"#).unwrap();
        assert!(!ok.is_error, "isError defaults to false");
        assert!(
            parse_completion(br#"{"content":[],"isError":true,"extra":1}"#)
                .unwrap()
                .is_error,
            "unknown keys are ignored"
        );
        for (what, body) in [
            ("duplicate content key", r#"{"content":[],"content":[]}"#),
            (
                "duplicate isError key (case folded)",
                r#"{"content":[],"isError":false,"iserror":true}"#,
            ),
            ("not json", "nope"),
            ("an array body", "[]"),
            ("no content", r#"{"isError":false}"#),
            ("content not an array", r#"{"content":"x"}"#),
            ("isError a string", r#"{"content":[],"isError":"true"}"#),
            ("isError a number", r#"{"content":[],"isError":1}"#),
            ("isError null", r#"{"content":[],"isError":null}"#),
        ] {
            let r = err(body);
            assert!(matches!(r, Reason::InvalidRequest(_)), "{what}: {r:?}");
        }
        // A decoded estimate over 16 MiB is 413 (about 17.3 MiB of base64 payload).
        let big = format!(
            r#"{{"content":[{{"type":"image","mimeType":"image/png","data":"{}"}}]}}"#,
            "A".repeat(23_000_000)
        );
        assert_eq!(err(&big), Reason::BodyTooLarge);
        let small = format!(
            r#"{{"content":[{{"type":"image","mimeType":"image/png","data":"{}"}}]}}"#,
            "A".repeat(1_000)
        );
        assert!(
            parse_completion(small.as_bytes()).is_ok(),
            "positive control"
        );
    }

    const NOTE_NOT_STRING: &str = "invalid_request_error: note must be a string";
    const NOTE_RULE: &str =
        "invalid_request_error: note must be 1 to 200 characters with no control characters";

    fn note_of(body: &str) -> Result<String, Reason> {
        parse_progress(body.as_bytes())
    }

    #[test]
    fn parse_progress_table() {
        assert_eq!(
            note_of(r#"{"note":"indexing 3 of 12"}"#),
            Ok("indexing 3 of 12".to_string())
        );
        assert_eq!(
            note_of(r#"{"note":"  padded \n"}"#),
            Ok("padded".to_string()),
            "trimmed before validation (G11)"
        );
        assert_eq!(
            note_of(r#"{"note":"x","extra":1}"#),
            Ok("x".to_string()),
            "unknown keys are ignored"
        );
        assert_eq!(
            note_of(&format!(r#"{{"note":"{}"}}"#, "x".repeat(200))).map(|n| n.len()),
            Ok(200)
        );
        assert_eq!(
            note_of(r#"{"note":"emoji 😀"}"#),
            Ok("emoji 😀".to_string())
        );
        // 0 and 201 characters, and a note that is only whitespace.
        for bad in [String::new(), "x".repeat(201), "   ".to_string()] {
            assert_eq!(
                note_of(&format!(r#"{{"note":"{bad}"}}"#)),
                Err(Reason::InvalidRequest(NOTE_RULE)),
                "{} chars",
                bad.len()
            );
        }
        // Control characters and line/paragraph separators INSIDE the note.
        for bad in [
            r"a\tb",
            r"a\nb",
            r"a\u0085b",
            r"a\u2028b",
            r"a\u2029b",
            r"a\u007fb",
            r"a\u0000b",
        ] {
            assert_eq!(
                note_of(&format!(r#"{{"note":"{bad}"}}"#)),
                Err(Reason::InvalidRequest(NOTE_RULE)),
                "{bad}"
            );
        }
        for bad in [
            r#"{}"#,
            r#"{"note":null}"#,
            r#"{"note":5}"#,
            r#"{"note":["a"]}"#,
            r#"{"note":{"a":1}}"#,
        ] {
            assert_eq!(
                note_of(bad),
                Err(Reason::InvalidRequest(NOTE_NOT_STRING)),
                "{bad}"
            );
        }
        assert_eq!(
            note_of(r#"{"note":"a","note":"b"}"#),
            Err(Reason::InvalidRequest(
                "invalid_request_error: duplicate keys in the request body"
            ))
        );
        assert_eq!(
            note_of(r#"{"note":"a","NOTE":"b"}"#),
            Err(Reason::InvalidRequest(
                "invalid_request_error: duplicate keys in the request body"
            )),
            "a case-folded repeat is a duplicate too"
        );
        assert_eq!(
            note_of("nope"),
            Err(Reason::InvalidRequest(
                "invalid_request_error: body is not valid JSON"
            ))
        );
        assert_eq!(
            note_of(r#"["note"]"#),
            Err(Reason::InvalidRequest(
                "invalid_request_error: body must be a JSON object"
            ))
        );
    }

    /// G19: the gateway rule and the store's description rule (and so the migration CHECK) agree on one shared table.
    #[test]
    fn the_note_rule_and_the_description_rule_agree() {
        let table: Vec<String> = vec![
            "ok".into(),
            "a\tb".into(),
            "a\nb".into(),
            "a\u{7f}b".into(),
            "a\u{85}b".into(),
            "a\u{2028}b".into(),
            "a\u{2029}b".into(),
            "emoji 😀".into(),
            "x".repeat(200),
            "x".repeat(201),
            String::new(),
        ];
        for s in table {
            let body = serde_json::json!({ "note": s }).to_string();
            assert_eq!(
                parse_progress(body.as_bytes()).is_ok(),
                task::valid_description(s.trim()),
                "{s:?}"
            );
        }
    }
}
