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
    let stored: Option<Option<String>> =
        sqlx::query_scalar("SELECT credential_ref FROM channel_instance WHERE id = $1")
            .bind(instance_id)
            .fetch_optional(pool)
            .await?;
    Ok(match stored.flatten() {
        Some(expected_hash) => {
            let presented_hash = kubeclaw_store::registry::hash_credential(presented);
            constant_time_eq(expected_hash.as_bytes(), presented_hash.as_bytes())
        }
        None => false,
    })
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
