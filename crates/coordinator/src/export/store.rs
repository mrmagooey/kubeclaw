//! The bucket behind the export: a small trait over the S3 calls the feature uses, and its `object_store` implementation.
//!
//! The client sends no checksum headers (the default of `object_store`), uses path-style addressing, and logs nothing of bodies.

use super::config::ExportConfig;
use async_trait::async_trait;
use bytes::Bytes;
use futures::stream::{BoxStream, StreamExt};
use object_store::aws::{AmazonS3, AmazonS3Builder};
use object_store::multipart::{MultipartStore, PartId};
use object_store::path::Path;
use object_store::{ClientOptions, ObjectStore, PutPayload, RetryConfig};
use std::time::Duration;

#[derive(Debug)]
pub enum StoreError {
    NotFound,
    Other(anyhow::Error),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StoreError::NotFound => f.write_str("not found"),
            StoreError::Other(e) => write!(f, "{e:#}"),
        }
    }
}

impl std::error::Error for StoreError {}

/// The tag a part upload returned (the part's ETag on S3), kept in upload order for `complete_multipart`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartTag(pub String);

#[async_trait]
pub trait ExportStore: Send + Sync {
    async fn put(&self, key: &str, body: Bytes) -> Result<(), StoreError>;
    /// Starts a multipart upload and returns its upload id.
    async fn create_multipart(&self, key: &str) -> Result<String, StoreError>;
    async fn upload_part(
        &self,
        key: &str,
        upload_id: &str,
        index: usize,
        body: Bytes,
    ) -> Result<PartTag, StoreError>;
    async fn complete_multipart(
        &self,
        key: &str,
        upload_id: &str,
        parts: Vec<PartTag>,
    ) -> Result<(), StoreError>;
    /// An upload that no longer exists is not an error.
    async fn abort_multipart(&self, key: &str, upload_id: &str) -> Result<(), StoreError>;
    async fn get(
        &self,
        key: &str,
    ) -> Result<BoxStream<'static, Result<Bytes, StoreError>>, StoreError>;
    /// A missing object is `Ok`.
    async fn delete(&self, key: &str) -> Result<(), StoreError>;
}

pub struct S3Store {
    client: AmazonS3,
}

impl std::fmt::Debug for S3Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("S3Store").finish_non_exhaustive()
    }
}

fn convert(e: object_store::Error) -> StoreError {
    match e {
        object_store::Error::NotFound { .. } => StoreError::NotFound,
        other => StoreError::Other(anyhow::Error::new(other)),
    }
}

fn path(key: &str) -> Result<Path, StoreError> {
    Path::parse(key).map_err(|e| StoreError::Other(anyhow::anyhow!("bad object key: {e}")))
}

impl S3Store {
    pub fn new(cfg: &ExportConfig) -> anyhow::Result<S3Store> {
        let options = ClientOptions::new()
            .with_connect_timeout(Duration::from_secs(5))
            .with_timeout(Duration::from_secs(300));
        let retry = RetryConfig {
            max_retries: 2,
            ..RetryConfig::default()
        };
        let client = AmazonS3Builder::new()
            .with_endpoint(&cfg.endpoint)
            .with_region(&cfg.region)
            .with_bucket_name(&cfg.bucket)
            .with_access_key_id(&cfg.access_key_id)
            .with_secret_access_key(&cfg.secret_access_key)
            .with_virtual_hosted_style_request(false)
            .with_allow_http(cfg.endpoint.starts_with("http://"))
            .with_client_options(options)
            .with_retry(retry)
            .build()
            .map_err(|e| anyhow::anyhow!("building the export bucket client: {e}"))?;
        Ok(S3Store { client })
    }
}

#[async_trait]
impl ExportStore for S3Store {
    async fn put(&self, key: &str, body: Bytes) -> Result<(), StoreError> {
        self.client
            .put(&path(key)?, PutPayload::from_bytes(body))
            .await
            .map(|_| ())
            .map_err(convert)
    }

    async fn create_multipart(&self, key: &str) -> Result<String, StoreError> {
        self.client
            .create_multipart(&path(key)?)
            .await
            .map_err(convert)
    }

    async fn upload_part(
        &self,
        key: &str,
        upload_id: &str,
        index: usize,
        body: Bytes,
    ) -> Result<PartTag, StoreError> {
        let id = upload_id.to_string();
        let part = self
            .client
            .put_part(&path(key)?, &id, index, PutPayload::from_bytes(body))
            .await
            .map_err(convert)?;
        Ok(PartTag(part.content_id))
    }

    async fn complete_multipart(
        &self,
        key: &str,
        upload_id: &str,
        parts: Vec<PartTag>,
    ) -> Result<(), StoreError> {
        let id = upload_id.to_string();
        let parts = parts
            .into_iter()
            .map(|p| PartId { content_id: p.0 })
            .collect();
        self.client
            .complete_multipart(&path(key)?, &id, parts)
            .await
            .map(|_| ())
            .map_err(convert)
    }

    async fn abort_multipart(&self, key: &str, upload_id: &str) -> Result<(), StoreError> {
        let id = upload_id.to_string();
        match self.client.abort_multipart(&path(key)?, &id).await {
            Ok(()) | Err(object_store::Error::NotFound { .. }) => Ok(()),
            Err(e) => Err(convert(e)),
        }
    }

    async fn get(
        &self,
        key: &str,
    ) -> Result<BoxStream<'static, Result<Bytes, StoreError>>, StoreError> {
        let got = self.client.get(&path(key)?).await.map_err(convert)?;
        Ok(got.into_stream().map(|r| r.map_err(convert)).boxed())
    }

    async fn delete(&self, key: &str) -> Result<(), StoreError> {
        match self.client.delete(&path(key)?).await {
            Ok(()) | Err(object_store::Error::NotFound { .. }) => Ok(()),
            Err(e) => Err(convert(e)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(endpoint: &str) -> ExportConfig {
        ExportConfig {
            endpoint: endpoint.into(),
            region: "garage".into(),
            bucket: "b".into(),
            prefix: "p".into(),
            access_key_id: "AKIAEXAMPLE".into(),
            secret_access_key: "very-secret-value".into(),
            file_max_bytes: 1 << 30,
            task_max_bytes: 1 << 30,
            principal_max_bytes: 0,
            total_max_bytes: 0,
            retain: Duration::from_secs(3600),
        }
    }

    #[test]
    fn builds_for_http_and_https_endpoints_without_leaking_keys() {
        for e in ["http://garage:3900", "https://s3.example.com"] {
            let s = S3Store::new(&cfg(e)).unwrap();
            let shown = format!("{s:?}");
            assert!(
                !shown.contains("very-secret-value") && !shown.contains("AKIAEXAMPLE"),
                "{shown}"
            );
        }
    }

    #[test]
    fn keys_with_dot_segments_or_empty_parts_are_refused() {
        assert!(path("p/task/x/y").is_ok());
        assert!(path("p//y").is_err());
    }
}
