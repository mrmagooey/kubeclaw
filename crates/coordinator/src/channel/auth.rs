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

#[cfg(test)]
mod tests {
    use super::*;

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
