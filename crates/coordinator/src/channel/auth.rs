/// gRPC metadata key a channel adapter must present on every `Session` call
/// (architecture spec §6.1/§4.5).
pub const CRED_HEADER: &str = "x-kubeclaw-channel-credential";

/// Extracts the per-instance credential from gRPC metadata. A connection
/// with no credential at all is rejected outright. Verifying the
/// credential's *value* against the credential store needs a Postgres
/// lookup and a broker-issued per-instance credential to check it against
/// -- both land in a later task; this enforces presence only, matching the
/// scope M1's conformance fake coordinator already used for the identical
/// check (`conformance/channel/src/lib.rs`'s `MISSING_CREDENTIAL_REJECTED`).
// `tonic::Status` is large; matches the identical allow on kubeclaw-proto's
// generated `channel` module, which returns the same error type.
#[allow(clippy::result_large_err)]
pub fn require_credential<T>(request: &tonic::Request<T>) -> Result<String, tonic::Status> {
    let value = request.metadata().get(CRED_HEADER).ok_or_else(|| {
        tonic::Status::unauthenticated("missing x-kubeclaw-channel-credential metadata")
    })?;
    value.to_str().map(str::to_string).map_err(|_| {
        tonic::Status::unauthenticated("x-kubeclaw-channel-credential metadata must be valid UTF-8")
    })
}

/// Constant-time byte comparison, so a bad credential guess can't be
/// narrowed down one byte at a time by timing the mismatch. No new
/// dependency: this is a few lines of stdlib, not something that needs
/// `subtle` pulled in for one comparison.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// The one query both `verify_channel_credential` and
/// `verified_hash_still_current` need: `channel_instance.credential_ref`,
/// the stored SHA-256 hex digest, or `None` if the instance itself doesn't
/// exist. Factored out purely so the two callers can't drift onto two
/// slightly different queries of the same fact.
async fn fetch_credential_ref(
    pool: &sqlx::PgPool,
    instance_id: &str,
) -> Result<Option<Option<String>>, sqlx::Error> {
    sqlx::query_scalar("SELECT credential_ref FROM channel_instance WHERE id = $1")
        .bind(instance_id)
        .fetch_optional(pool)
        .await
}

/// Verifies a connection's presented credential against the
/// `channel_instance` row's own bearer secret in Postgres -- the "value"
/// half of the check `require_credential` above deliberately left for a
/// later task. Fails closed: a channel instance that doesn't exist, or one
/// seeded with no credential at all (`credential_ref IS NULL`), is treated
/// identically to a wrong credential -- never as "no check configured, let
/// it through".
///
/// `credential_ref` stores a SHA-256 hex digest of the credential (A3,
/// `kubeclaw_store::registry::hash_credential` -- minted by
/// `put_channel_instance`/`rotate_channel_instance_credential`, the same
/// function this call hashes `presented` with), never the credential
/// itself: the presented value is hashed here and the two DIGESTS are
/// compared in constant time, closing the plaintext-secret-at-rest gap the
/// prior revision's `ponytail:` comment named as its own upgrade path.
pub async fn verify_channel_credential(
    pool: &sqlx::PgPool,
    instance_id: &str,
    presented: &str,
) -> anyhow::Result<bool> {
    let stored = fetch_credential_ref(pool, instance_id).await?;
    Ok(match stored.flatten() {
        Some(expected_hash) => {
            let presented_hash = kubeclaw_store::registry::hash_credential(presented);
            constant_time_eq(expected_hash.as_bytes(), presented_hash.as_bytes())
        }
        None => false,
    })
}

/// (W2 fix round 2, review follow-up) Reports whether `verified_hash` --
/// the hash a channel `Session`'s `Register` frame was already verified
/// against, at `attach` time -- still equals this instance's CURRENTLY
/// stored credential hash. Called once, immediately after `attach`, by the
/// session itself (`channel::mod::handle_connection_body`), which
/// self-revokes if this reports `false`.
///
/// Closes an ordering gap `ConnectionRegistry::revoke` alone cannot:
/// `revoke` only ever runs pinned to the specific rotate/delete write that
/// produced it. If an adapter's `verify_channel_credential` call reads the
/// OLD hash an instant before a rotation commits, and its `attach` lands
/// AFTER both that commit AND the rotation's own `revoke` call (which,
/// finding nothing attached yet, cancelled nothing), that session would
/// otherwise never see ANY revoke for the rest of its life and would run
/// forever on a credential that is already invalid. This call is what
/// gives that specific session one more chance to notice, on its own,
/// immediately after it attaches.
///
/// Fails closed: the instance no longer existing, its credential having
/// been cleared (`credential_ref IS NULL`), and the hash simply differing
/// are all indistinguishable "not current" (`Ok(false)`) outcomes here --
/// there is no case among them where "still fine" is the correct read.
///
/// (Review follow-up) A query error is deliberately NOT folded into that
/// same `Ok(false)` anymore: a transient Postgres blip and "the credential
/// was actually rotated or deleted" are different failure modes, and
/// collapsing them made a DB hiccup self-revoke the session under a
/// misleading "already rotated" log, with no error ever recorded. This
/// returns `Err` instead, matching `verify_channel_credential`'s own
/// sibling signature; the caller (`channel::mod::handle_connection_body`)
/// still self-revokes on `Err` -- so the overall behavior stays
/// fail-closed -- but logs the DB error distinctly via `tracing::error!`
/// rather than emitting the "rotated/deleted" warning for what may just be
/// an outage.
///
/// Not constant-time: unlike `verify_channel_credential`, `verified_hash`
/// is never an external guess an attacker is probing bit by bit -- it is
/// this same session's own already-verified hash, computed server-side,
/// being checked for staleness.
pub async fn verified_hash_still_current(
    pool: &sqlx::PgPool,
    instance_id: &str,
    verified_hash: &str,
) -> anyhow::Result<bool> {
    let stored = fetch_credential_ref(pool, instance_id).await?;
    Ok(matches!(stored, Some(Some(current)) if current == verified_hash))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constant_time_eq_matches_identical_bytes() {
        assert!(constant_time_eq(b"same-secret", b"same-secret"));
    }

    #[test]
    fn constant_time_eq_rejects_different_bytes_of_the_same_length() {
        assert!(!constant_time_eq(b"secret-aaaa", b"secret-bbbb"));
    }

    #[test]
    fn constant_time_eq_rejects_different_lengths_without_panicking() {
        assert!(!constant_time_eq(b"short", b"a much longer value"));
    }

    #[test]
    fn require_credential_extracts_the_header_value() {
        let mut req = tonic::Request::new(());
        req.metadata_mut().insert(
            CRED_HEADER,
            tonic::metadata::MetadataValue::try_from("secret-cred").unwrap(),
        );
        assert_eq!(require_credential(&req).unwrap(), "secret-cred");
    }

    #[test]
    fn require_credential_rejects_a_missing_header() {
        let req = tonic::Request::new(());
        let err = require_credential(&req).unwrap_err();
        assert_eq!(err.code(), tonic::Code::Unauthenticated);
    }
}
