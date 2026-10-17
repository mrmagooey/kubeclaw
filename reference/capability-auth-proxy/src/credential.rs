//! Upstream credential reader. The file is re-read on every call so rotation
//! takes effect without a restart.

use std::fmt;
use std::path::Path;

#[derive(Debug, PartialEq, Eq)]
pub enum CredentialError {
    Unreadable(String),
    Empty,
}

impl fmt::Display for CredentialError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unreadable(why) => write!(f, "upstream token file unreadable: {why}"),
            Self::Empty => write!(f, "upstream token file is empty"),
        }
    }
}

impl std::error::Error for CredentialError {}

/// Read and trim the upstream token from `path`.
pub fn read_upstream_token(path: &Path) -> Result<String, CredentialError> {
    let raw =
        std::fs::read_to_string(path).map_err(|e| CredentialError::Unreadable(e.to_string()))?;
    let token = raw.trim();
    if token.is_empty() {
        return Err(CredentialError::Empty);
    }
    if http::HeaderValue::from_str(&format!("Bearer {token}")).is_err() {
        return Err(CredentialError::Unreadable(
            "token contains characters not allowed in a header".into(),
        ));
    }
    Ok(token.to_string())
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
        assert_eq!(read_upstream_token(&write(&d, "tok\n")), Ok("tok".into()));
    }

    #[test]
    fn trims_crlf_and_spaces() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(
            read_upstream_token(&write(&d, "  tok \r\n")),
            Ok("tok".into())
        );
    }

    #[test]
    fn missing_file_is_unreadable() {
        let r = read_upstream_token(Path::new("/nonexistent/definitely/missing"));
        assert!(matches!(r, Err(CredentialError::Unreadable(_))));
    }

    #[test]
    fn empty_or_whitespace_is_empty() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(
            read_upstream_token(&write(&d, "")),
            Err(CredentialError::Empty)
        );
        assert_eq!(
            read_upstream_token(&write(&d, " \n")),
            Err(CredentialError::Empty)
        );
    }

    #[test]
    fn rereads_reflect_changes() {
        let d = tempfile::tempdir().unwrap();
        let p = write(&d, "a");
        assert_eq!(read_upstream_token(&p), Ok("a".into()));
        std::fs::write(&p, "b").unwrap();
        assert_eq!(read_upstream_token(&p), Ok("b".into()));
    }

    #[test]
    fn embedded_control_character_is_unreadable() {
        let d = tempfile::tempdir().unwrap();
        let r = read_upstream_token(&write(&d, "ab\ncd"));
        assert!(matches!(r, Err(CredentialError::Unreadable(_))));
    }
}
