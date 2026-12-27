//! `GET /v1/broker/jobs/:jid` (docs/specs/2026-12-25-v2-token-binding.md): the tool broker asks whether a Job is live, and the address
//! of its pod once known. Any replica answers straight from Postgres (the registry is a table, so nothing is forwarded to an owner).
//!
//! Authentication is a `broker-job-query` token (audience `coordinator`, at most 30 s of life) in `Authorization: Bearer`, bound to
//! the Job in the path: a token minted for another Job is a 403. No other token type verifies. Like the egress report route this one
//! refuses (403) any request carrying a workload credential header, because a request that has one came from a workload through the
//! broker's passthrough route, which strips the bearer but forwards everything else.
//!
//! **Pool.** The route takes no pre-auth permit. The token is verified (it needs no lookup) and bound to the Job in the path first;
//! only then the request takes one permit of the `broker_jobs` pool (32 in flight by default), held for the registry read. A request
//! without a valid token therefore holds no slot, and a flood of other routes cannot starve the broker's own liveness reads.
//!
//! Answers (every one carries `Cache-Control: no-store`; the body never has more than `live` and `pod_ip`):
//! - 200 `{"live":true,"pod_ip":"<ip>"}`: the Job is live and its pod address is recorded.
//! - 200 `{"live":true}`: the Job is live and its pod address is not recorded yet.
//! - 200 `{"live":false}`: the Job has ended.
//! - 404: the Job id is not in the registry. 400: the path is not a canonical lower-case hyphenated uuid. 401: no or a bad token.
//!   403: a workload header, or a token for another Job. 429 with `Retry-After: 1` (one second): the `broker_jobs` pool is full.
//! - 500: the database failed. Never `live:false`: the broker treats a 5xx as unavailable and fails closed.

use super::error::Reason;
use super::permits::Pool;
use super::GatewayState;
use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, HeaderValue};
use axum::response::{IntoResponse, Response};
use axum::Json;
use kubeclaw_broker::token::BrokerJobQueryVerify;
use kubeclaw_store::egress::{job_liveness, JobLiveness};
use serde_json::json;
use std::sync::Arc;

/// Headers a workload's own credentials travel in; a request carrying one came through the passthrough.
const WORKLOAD_CREDENTIAL_HEADERS: [&str; 3] =
    ["x-api-key", "x-kubeclaw-delegation", "x-kubeclaw-token"];

pub(crate) async fn handler(
    State(state): State<Arc<GatewayState>>,
    Path(jid): Path<String>,
    headers: HeaderMap,
) -> Response {
    let mut resp = match run(&state, &jid, &headers).await {
        Ok(resp) => resp,
        Err(reason) => reason.into_response(),
    };
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

use kubeclaw_broker::token::canonical_uuid as canonical_jid;

fn bearer(headers: &HeaderMap) -> Result<&str, Reason> {
    let value = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .ok_or(Reason::NoToken)?;
    let (scheme, token) = value.split_once(' ').ok_or(Reason::BadToken)?;
    let token = token.trim();
    if !scheme.eq_ignore_ascii_case("bearer") || token.is_empty() {
        return Err(Reason::BadToken);
    }
    Ok(token)
}

async fn run(
    state: &Arc<GatewayState>,
    raw_jid: &str,
    headers: &HeaderMap,
) -> Result<Response, Reason> {
    if WORKLOAD_CREDENTIAL_HEADERS
        .iter()
        .any(|h| headers.contains_key(*h))
    {
        tracing::debug!("broker job query refused: the request carries a workload credential header (it came through the broker passthrough)");
        return Err(Reason::NotPermitted);
    }
    let jid = canonical_jid(raw_jid).ok_or(Reason::InvalidRequest(
        "invalid_request_error: the job id must be a lower-case hyphenated uuid",
    ))?;
    let claims = state
        .keyring
        .verifying_only()
        .verify_broker_job_query(bearer(headers)?)
        .map_err(|e| {
            tracing::debug!(error = ?e, "broker job query refused a bearer");
            Reason::BadToken
        })?;
    if claims.jid != raw_jid {
        tracing::warn!("broker job query refused: the token is bound to another job");
        return Err(Reason::NotPermitted);
    }
    // The token and its binding to this Job passed without a lookup, so only now is a slot spent: a flood without a valid token holds
    // none. The permit lives to the end of the registry read.
    let _permit = state.take_route_via(Pool::BrokerJobs, 1, "broker")?;
    let liveness = job_liveness(&state.pool, jid).await.map_err(|e| {
        tracing::error!(error = ?e, "broker job query: reading the job registry failed");
        Reason::Internal
    })?;
    Ok(match liveness {
        JobLiveness::Live { pod_ip: Some(ip) } => {
            Json(json!({"live": true, "pod_ip": ip.to_string()})).into_response()
        }
        JobLiveness::Live { pod_ip: None } => Json(json!({"live": true})).into_response(),
        JobLiveness::Ended => Json(json!({"live": false})).into_response(),
        JobLiveness::Unknown => return Err(Reason::NotFound),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_canonical_form_is_a_job_id() {
        let id = "0b9a3c1e-5d2f-4e7a-8c61-9f0d2b3a4c5e";
        assert!(canonical_jid(id).is_some());
        for bad in [
            "0B9A3C1E-5D2F-4E7A-8C61-9F0D2B3A4C5E",
            "{0b9a3c1e-5d2f-4e7a-8c61-9f0d2b3a4c5e}",
            "0b9a3c1e5d2f4e7a8c619f0d2b3a4c5e",
            "urn:uuid:0b9a3c1e-5d2f-4e7a-8c61-9f0d2b3a4c5e",
            "0b9a3c1e-5d2f-4e7a-8c61-9f0d2b3a4c5",
            "",
        ] {
            assert!(canonical_jid(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn bearer_needs_the_scheme_and_a_token() {
        let h = |v: &str| {
            let mut m = HeaderMap::new();
            m.insert(header::AUTHORIZATION, HeaderValue::from_str(v).unwrap());
            m
        };
        assert_eq!(bearer(&h("Bearer abc")).unwrap(), "abc");
        assert!(bearer(&h("Basic abc")).is_err());
        assert!(bearer(&h("Bearer ")).is_err());
        assert!(bearer(&HeaderMap::new()).is_err());
    }
}
