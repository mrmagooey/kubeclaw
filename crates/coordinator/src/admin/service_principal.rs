//! Service-principal helpers shared by the admin routes that create or repair a `svc:<capability>` principal: the
//! service-token mint/rotate routes (spec §4.10) and, since G6a, the capability put route (a manifest with `workload`
//! creates its principal at registration, so it must not be left unmetered).

use super::AdminState;
use crate::quota::{self, QuotaKind};
use axum::http::StatusCode;

/// Default buckets for a NEW service principal: 60 calls, refilling 60/hour.
const DEFAULT_BUCKET_CAPACITY: f64 = 60.0;
const DEFAULT_BUCKET_REFILL_PER_SECOND: f64 = 60.0 / 3600.0;

/// Insert-if-absent on EVERY mint/rotate/put, so a bucket lost to a partial failure is repaired (no bucket =
/// unmetered) and operator-tuned values are never overwritten.
pub(crate) async fn ensure_default_buckets(
    state: &AdminState,
    id: uuid::Uuid,
) -> Result<(), (StatusCode, String)> {
    for kind in [
        QuotaKind::LlmCall,
        QuotaKind::ToolInvocation,
        QuotaKind::EmbeddingCall,
    ] {
        quota::ensure_principal_bucket(
            &state.pool,
            id,
            kind,
            DEFAULT_BUCKET_CAPACITY,
            DEFAULT_BUCKET_REFILL_PER_SECOND,
        )
        .await
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, String::new()))?;
    }
    Ok(())
}
