//! `RoutedSecretStore`: serves legacy `File` locators from the mounted secrets directory and everything else from the
//! selected backend (docs/specs/2026-10-10-v2-secret-backends.md section 4.1, 4.5).
//!
//! Static catalog entries keep their `Secret`/`file` credential refs whatever `KUBECLAW_SECRET_BACKEND` is: the backend
//! holds managed and external secrets, the secrets directory holds the operator's long-standing catalog credentials (the
//! LLM key, OIDC secret, ...). Without this router the Kubernetes and Vault stores answer `Denied` for a `File` locator,
//! so selecting either backend broke every static catalog entry that used a file credential.

use super::{FileSecretStore, SecretError, SecretLocator, SecretStore, StoredSecret};

pub struct RoutedSecretStore<S> {
    file: FileSecretStore,
    backend: S,
}

impl<S> RoutedSecretStore<S> {
    pub fn new(file: FileSecretStore, backend: S) -> Self {
        Self { file, backend }
    }
}

#[async_trait::async_trait]
impl<S: SecretStore> SecretStore for RoutedSecretStore<S> {
    async fn get(&self, r: &SecretLocator) -> Result<StoredSecret, SecretError> {
        match r {
            SecretLocator::File { .. } => self.file.get(r).await,
            _ => self.backend.get(r).await,
        }
    }

    // Writes never go to the file store (it is read-only and would answer `Denied` anyway): the backend decides.
    async fn put(&self, r: &SecretLocator, v: &StoredSecret) -> Result<u64, SecretError> {
        self.backend.put(r, v).await
    }

    async fn delete(&self, r: &SecretLocator) -> Result<(), SecretError> {
        self.backend.delete(r).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secrets::{ExternalRef, SecretOwner};
    use std::sync::Mutex;
    use zeroize::Zeroizing;

    /// A backend that records the locators it was asked about and denies `File` the way the real ones do.
    #[derive(Default)]
    struct Recording {
        gets: Mutex<Vec<SecretLocator>>,
        puts: Mutex<Vec<SecretLocator>>,
        deletes: Mutex<Vec<SecretLocator>>,
    }

    #[async_trait::async_trait]
    impl SecretStore for Recording {
        async fn get(&self, r: &SecretLocator) -> Result<StoredSecret, SecretError> {
            self.gets.lock().unwrap().push(r.clone());
            match r {
                SecretLocator::File { .. } => Err(SecretError::Denied),
                _ => Ok(StoredSecret {
                    value: Zeroizing::new("from-backend".to_string()),
                    binding: None,
                }),
            }
        }
        async fn put(&self, r: &SecretLocator, _: &StoredSecret) -> Result<u64, SecretError> {
            self.puts.lock().unwrap().push(r.clone());
            match r {
                SecretLocator::File { .. } => Err(SecretError::Denied),
                _ => Ok(7),
            }
        }
        async fn delete(&self, r: &SecretLocator) -> Result<(), SecretError> {
            self.deletes.lock().unwrap().push(r.clone());
            match r {
                SecretLocator::File { .. } => Err(SecretError::Denied),
                _ => Ok(()),
            }
        }
    }

    fn routed(dir: &tempfile::TempDir) -> RoutedSecretStore<Recording> {
        RoutedSecretStore::new(
            FileSecretStore {
                base_dir: dir.path().to_path_buf(),
            },
            Recording::default(),
        )
    }

    #[tokio::test]
    async fn a_file_locator_is_served_from_the_secrets_dir_never_from_the_backend() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("broker-credentials")).unwrap();
        std::fs::write(
            dir.path().join("broker-credentials").join("k"),
            "from-file\n",
        )
        .unwrap();
        let s = routed(&dir);
        let got = s
            .get(&SecretLocator::File {
                name: "broker-credentials".into(),
                key: "k".into(),
            })
            .await
            .unwrap();
        assert_eq!(got.value.as_str(), "from-file");
        assert!(
            s.backend.gets.lock().unwrap().is_empty(),
            "the backend must not see a File locator"
        );
    }

    #[tokio::test]
    async fn a_missing_file_stays_not_found_and_does_not_fall_through_to_the_backend() {
        let dir = tempfile::tempdir().unwrap();
        let s = routed(&dir);
        let r = s
            .get(&SecretLocator::File {
                name: "nope".into(),
                key: "k".into(),
            })
            .await;
        assert!(matches!(r, Err(SecretError::NotFound)));
        assert!(s.backend.gets.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn managed_and_external_locators_go_to_the_backend_and_never_read_a_file() {
        let dir = tempfile::tempdir().unwrap();
        // A file whose path would match if the router ever mapped a managed/external locator onto the directory.
        std::fs::create_dir_all(dir.path().join("shared")).unwrap();
        std::fs::write(dir.path().join("shared").join("k"), "from-file").unwrap();
        let s = routed(&dir);
        for loc in [
            SecretLocator::Managed {
                owner: SecretOwner::Shared,
                key: "k".into(),
            },
            SecretLocator::External(ExternalRef::K8s {
                name: "shared".into(),
                key: "k".into(),
            }),
        ] {
            assert_eq!(s.get(&loc).await.unwrap().value.as_str(), "from-backend");
        }
        assert_eq!(s.backend.gets.lock().unwrap().len(), 2);
    }

    fn value() -> StoredSecret {
        StoredSecret {
            value: Zeroizing::new("x".to_string()),
            binding: None,
        }
    }

    #[tokio::test]
    async fn writes_and_deletes_are_the_backends() {
        let dir = tempfile::tempdir().unwrap();
        let s = routed(&dir);
        let loc = SecretLocator::Managed {
            owner: SecretOwner::Shared,
            key: "k".into(),
        };
        assert_eq!(s.put(&loc, &value()).await.unwrap(), 7);
        s.delete(&loc).await.unwrap();
        assert_eq!(
            s.backend.puts.lock().unwrap().as_slice(),
            std::slice::from_ref(&loc)
        );
        assert_eq!(
            s.backend.deletes.lock().unwrap().as_slice(),
            std::slice::from_ref(&loc)
        );
    }

    /// A File put/delete is the BACKEND's to refuse (it answers Denied, as the real stores do); the router never lets it touch
    /// the secrets directory, so a write cannot clobber or remove a mounted catalog credential.
    #[tokio::test]
    async fn a_file_put_and_delete_reach_the_backend_and_are_denied_never_the_file_store() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("creds")).unwrap();
        let path = dir.path().join("creds").join("k");
        std::fs::write(&path, "original").unwrap();
        let s = routed(&dir);
        let loc = SecretLocator::File {
            name: "creds".into(),
            key: "k".into(),
        };
        assert!(matches!(
            s.put(&loc, &value()).await,
            Err(SecretError::Denied)
        ));
        assert!(matches!(s.delete(&loc).await, Err(SecretError::Denied)));
        assert_eq!(s.backend.puts.lock().unwrap().len(), 1);
        assert_eq!(s.backend.deletes.lock().unwrap().len(), 1);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "original");
    }

    /// The production composition: CachedSecretStore(RoutedSecretStore(file, backend)).
    #[tokio::test]
    async fn composed_with_the_cache_a_file_get_is_never_cached_and_a_file_put_reaches_the_backend()
    {
        use crate::secrets::CachedSecretStore;
        use std::time::Duration;
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("creds")).unwrap();
        let path = dir.path().join("creds").join("k");
        std::fs::write(&path, "v1").unwrap();
        let store = CachedSecretStore::new(
            RoutedSecretStore::new(
                FileSecretStore {
                    base_dir: dir.path().to_path_buf(),
                },
                Recording::default(),
            ),
            Duration::from_secs(60),
        );
        let loc = SecretLocator::File {
            name: "creds".into(),
            key: "k".into(),
        };
        assert_eq!(store.get(&loc).await.unwrap().value.as_str(), "v1");
        std::fs::write(&path, "v2").unwrap();
        assert_eq!(
            store.get(&loc).await.unwrap().value.as_str(),
            "v2",
            "a file value must be re-read, never served from the cache"
        );
        assert!(matches!(
            store.put(&loc, &value()).await,
            Err(SecretError::Denied)
        ));
    }
}
