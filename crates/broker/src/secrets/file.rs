//! The legacy backend: one file per key under `base_dir/<name>/<key>`, the layout a mounted Kubernetes Secret volume
//! gives for free. Read-only: it can neither hold managed secrets nor external pointers.

use std::path::PathBuf;

use zeroize::Zeroizing;

use super::{SecretError, SecretLocator, SecretStore, StoredSecret};

pub struct FileSecretStore {
    pub base_dir: PathBuf,
}

/// True if `component` is safe to use as a single path segment joined onto a base directory: no separator of either
/// flavour, and not a `.`/`..` segment. The catalog is operator-authored, not workload-controlled, so this is not
/// reachable from a request today; rejecting (not sanitising) keeps the defence symmetric with the URL-path guard in
/// `proxy.rs`.
fn is_safe_path_component(component: &str) -> bool {
    !component.is_empty()
        && !component.contains('/')
        && !component.contains('\\')
        && component != "."
        && component != ".."
}

#[async_trait::async_trait]
impl SecretStore for FileSecretStore {
    async fn get(&self, r: &SecretLocator) -> Result<StoredSecret, SecretError> {
        let SecretLocator::File { name, key } = r else {
            // A managed or external locator on the file backend: this backend holds neither.
            return Err(SecretError::Denied);
        };
        if !is_safe_path_component(name) || !is_safe_path_component(key) {
            return Err(SecretError::Denied);
        }
        let path = self.base_dir.join(name).join(key);
        match tokio::fs::read_to_string(&path).await {
            Ok(raw) => {
                let raw = Zeroizing::new(raw);
                Ok(StoredSecret {
                    value: Zeroizing::new(raw.trim_end_matches('\n').to_string()),
                    binding: None,
                })
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(SecretError::NotFound),
            Err(e) => Err(SecretError::Unavailable(format!(
                "reading secret file {name}/{key}: {}",
                e.kind()
            ))),
        }
    }

    async fn put(&self, _r: &SecretLocator, _v: &StoredSecret) -> Result<u64, SecretError> {
        Err(SecretError::Denied)
    }

    async fn delete(&self, _r: &SecretLocator) -> Result<(), SecretError> {
        Err(SecretError::Denied)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secrets::{ExternalRef, SecretOwner};

    fn file(name: &str, key: &str) -> SecretLocator {
        SecretLocator::File {
            name: name.into(),
            key: key.into(),
        }
    }

    fn store(dir: &tempfile::TempDir) -> FileSecretStore {
        FileSecretStore {
            base_dir: dir.path().to_path_buf(),
        }
    }

    #[tokio::test]
    async fn reads_a_legitimate_secret_and_trims_trailing_newlines_only() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("creds")).unwrap();
        std::fs::write(dir.path().join("creds").join("token"), "s3cr3t\n\n").unwrap();
        std::fs::write(
            dir.path().join("creds").join("spaced"),
            "  lead and trail  ",
        )
        .unwrap();
        let s = store(&dir);
        let got = s.get(&file("creds", "token")).await.unwrap();
        assert_eq!(got.value.as_str(), "s3cr3t");
        assert!(got.binding.is_none());
        assert_eq!(
            s.get(&file("creds", "spaced"))
                .await
                .unwrap()
                .value
                .as_str(),
            "  lead and trail  "
        );
    }

    /// Fail closed: a value that cannot be decoded never becomes an empty or default secret.
    #[tokio::test]
    async fn an_undecodable_value_is_an_error_never_a_permissive_default() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("creds")).unwrap();
        std::fs::write(
            dir.path().join("creds").join("bin"),
            [0xff, 0xfe, 0x00, 0xc3, 0x28],
        )
        .unwrap();
        let err = store(&dir).get(&file("creds", "bin")).await.unwrap_err();
        assert!(matches!(err, SecretError::Unavailable(_)), "{err}");
    }

    #[tokio::test]
    async fn a_directory_where_a_file_is_expected_is_an_error_not_an_empty_value() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("creds").join("token")).unwrap();
        assert!(store(&dir).get(&file("creds", "token")).await.is_err());
    }

    #[tokio::test]
    async fn a_missing_file_is_not_found_not_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let err = store(&dir).get(&file("creds", "absent")).await.unwrap_err();
        assert!(matches!(err, SecretError::NotFound), "{err}");
    }

    #[tokio::test]
    async fn traversal_names_and_keys_are_denied() {
        let dir = tempfile::tempdir().unwrap();
        let s = store(&dir);
        for (name, key) in [
            ("..", "token"),
            ("creds", "../../etc/passwd"),
            ("creds/../../etc", "passwd"),
            // A bare leading '/' is covered by the separator check; pinned explicitly because `PathBuf::join` treats an
            // absolute-looking component specially.
            ("/etc/passwd", "token"),
            ("", "token"),
            ("creds", ""),
            (".", "token"),
            ("creds", "a\\b"),
        ] {
            let err = s.get(&file(name, key)).await.unwrap_err();
            assert!(
                matches!(err, SecretError::Denied),
                "{name:?}/{key:?}: {err}"
            );
        }
    }

    #[tokio::test]
    async fn managed_and_external_locators_are_denied_because_this_backend_holds_neither() {
        let dir = tempfile::tempdir().unwrap();
        let s = store(&dir);
        for loc in [
            SecretLocator::Managed {
                owner: SecretOwner::Shared,
                key: "k".into(),
            },
            SecretLocator::Managed {
                owner: SecretOwner::User(uuid::Uuid::from_u128(1)),
                key: "k".into(),
            },
            SecretLocator::External(ExternalRef::K8s {
                name: "n".into(),
                key: "k".into(),
            }),
            SecretLocator::External(ExternalRef::Vault {
                path: "kv/a".into(),
                field: "f".into(),
            }),
        ] {
            assert!(
                matches!(s.get(&loc).await, Err(SecretError::Denied)),
                "{loc:?}"
            );
        }
    }

    #[tokio::test]
    async fn the_file_backend_is_read_only() {
        let dir = tempfile::tempdir().unwrap();
        let s = store(&dir);
        let v = StoredSecret {
            value: Zeroizing::new("x".into()),
            binding: None,
        };
        assert!(matches!(
            s.put(&file("creds", "token"), &v).await,
            Err(SecretError::Denied)
        ));
        assert!(matches!(
            s.delete(&file("creds", "token")).await,
            Err(SecretError::Denied)
        ));
        assert!(
            !dir.path().join("creds").exists(),
            "a refused put must not create anything"
        );
    }
}
