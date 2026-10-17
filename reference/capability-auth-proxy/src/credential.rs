//! Upstream credential reader. The file is re-read on every call so rotation
//! takes effect without a restart.

use std::fmt;
use std::path::Path;

#[derive(Debug, PartialEq, Eq)]
pub enum CredentialError {
    Unreadable(String),
    Empty,
    Invalid,
}

impl fmt::Display for CredentialError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unreadable(why) => write!(f, "upstream token file unreadable: {why}"),
            Self::Empty => write!(f, "upstream token file is empty"),
            Self::Invalid => write!(
                f,
                "upstream token contains characters not allowed in a header"
            ),
        }
    }
}

impl std::error::Error for CredentialError {}

/// A validated `Authorization: Bearer <token>` value for the upstream.
/// Marked sensitive; `Debug` never prints the token.
pub struct UpstreamToken(http::HeaderValue);

impl UpstreamToken {
    pub fn header_value(&self) -> &http::HeaderValue {
        &self.0
    }
}

impl fmt::Debug for UpstreamToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("UpstreamToken(<redacted>)")
    }
}

/// Read and trim the upstream token from `path`.
pub fn read_upstream_token(path: &Path) -> Result<UpstreamToken, CredentialError> {
    let raw =
        std::fs::read_to_string(path).map_err(|e| CredentialError::Unreadable(e.to_string()))?;
    let token = raw.trim();
    if token.is_empty() {
        return Err(CredentialError::Empty);
    }
    let mut v = http::HeaderValue::from_str(&format!("Bearer {token}"))
        .map_err(|_| CredentialError::Invalid)?;
    v.set_sensitive(true);
    Ok(UpstreamToken(v))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &tempfile::TempDir, content: &str) -> std::path::PathBuf {
        let p = dir.path().join("tok");
        std::fs::write(&p, content).unwrap();
        p
    }

    #[test]
    fn trims_trailing_newline() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(
            read_upstream_token(&write(&d, "tok\n"))
                .unwrap()
                .header_value(),
            "Bearer tok"
        );
    }

    #[test]
    fn trims_crlf_and_spaces() {
        let d = tempfile::tempdir().unwrap();
        let t = read_upstream_token(&write(&d, "  tok \r\n")).unwrap();
        assert_eq!(t.header_value(), "Bearer tok");
    }

    #[test]
    fn missing_file_is_unreadable() {
        let r = read_upstream_token(Path::new("/nonexistent/definitely/missing"));
        assert!(matches!(r, Err(CredentialError::Unreadable(_))));
    }

    #[test]
    fn empty_or_whitespace_is_empty() {
        let d = tempfile::tempdir().unwrap();
        let r = read_upstream_token(&write(&d, ""));
        assert_eq!(r.unwrap_err(), CredentialError::Empty);
        let r = read_upstream_token(&write(&d, " \n"));
        assert_eq!(r.unwrap_err(), CredentialError::Empty);
    }

    #[test]
    fn rereads_reflect_changes() {
        let d = tempfile::tempdir().unwrap();
        let p = write(&d, "a");
        assert_eq!(read_upstream_token(&p).unwrap().header_value(), "Bearer a");
        std::fs::write(&p, "b").unwrap();
        assert_eq!(read_upstream_token(&p).unwrap().header_value(), "Bearer b");
    }

    #[test]
    fn embedded_control_character_is_invalid() {
        let d = tempfile::tempdir().unwrap();
        let r = read_upstream_token(&write(&d, "ab\ncd"));
        assert_eq!(r.unwrap_err(), CredentialError::Invalid);
    }

    #[test]
    fn token_is_sensitive_and_debug_redacted() {
        let d = tempfile::tempdir().unwrap();
        let t = read_upstream_token(&write(&d, "secret")).unwrap();
        assert_eq!(t.header_value(), "Bearer secret");
        assert!(t.header_value().is_sensitive());
        assert_eq!(format!("{t:?}"), "UpstreamToken(<redacted>)");
    }
}
