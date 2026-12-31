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

/// The marker of a failure that says nothing about one object: the bucket could not be reached (the in-memory store raises it for tests).
#[derive(Debug)]
pub struct Unreachable;

impl std::fmt::Display for Unreachable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the bucket is unreachable")
    }
}

impl std::error::Error for Unreachable {}

impl StoreError {
    /// True for a failure of the connection to the bucket (connect, timeout, a 5xx answer): another object would fail the same way.
    /// A refusal that names one object (403, Object Lock, a bad key) is not.
    pub fn is_transport(&self) -> bool {
        let StoreError::Other(e) = self else {
            return false;
        };
        e.chain().any(|c| {
            if c.is::<Unreachable>() {
                return true;
            }
            match c.downcast_ref::<reqwest::Error>() {
                Some(r) => {
                    r.is_connect()
                        || r.is_timeout()
                        || r.is_request()
                        || r.status().is_some_and(|s| s.is_server_error())
                }
                None => false,
            }
        }) || transport_text(&format!("{e:#}"))
    }
}

/// object_store's retry layer reports exhausted retries and server answers as text only. The text after "Server returned" is the
/// server's status and body (the body is the server's to choose), so the connection markers are looked for only before it; a 5xx status
/// is the server failing, not a refusal of the object.
fn transport_text(t: &str) -> bool {
    let (before, answer) = match t.find("Server returned") {
        Some(at) => t.split_at(at),
        None => (t, ""),
    };
    before.contains("error sending request")
        || before.contains("timed out")
        || answer.starts_with("Server returned non-2xx status code: 5")
}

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
    /// Put, parts, complete, abort and delete: every request is bounded by the total request timeout.
    client: AmazonS3,
    /// Get only: no total timeout, so a long download is not cut mid-body. A stalled read is bounded by the caller (the content routes'
    /// 30 s no-progress watchdog drops the stream, which closes the connection), not by this client.
    reader: AmazonS3,
}

/// The total timeout of one bounded request (an upload part is at most 8 MiB).
const REQUEST_TIMEOUT: Duration = Duration::from_secs(300);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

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
        Self::with_request_timeout(cfg, REQUEST_TIMEOUT)
    }

    /// `allow_http` lives in the `ClientOptions`, so it is set there (a later `with_client_options` would replace it otherwise).
    fn options(cfg: &ExportConfig, request_timeout: Option<Duration>) -> ClientOptions {
        let options = ClientOptions::new()
            .with_allow_http(cfg.endpoint.starts_with("http://"))
            .with_connect_timeout(CONNECT_TIMEOUT);
        match request_timeout {
            Some(t) => options.with_timeout(t),
            None => options.with_timeout_disabled(),
        }
    }

    /// This client, unlike the coordinator's own, trusts the operating system's root certificates as well as the bundled ones (the
    /// `object_store` crate's reqwest does): an in-cluster store often sits behind a private CA the operator has installed.
    fn build(cfg: &ExportConfig, options: ClientOptions) -> anyhow::Result<AmazonS3> {
        let retry = RetryConfig {
            max_retries: 2,
            ..RetryConfig::default()
        };
        AmazonS3Builder::new()
            .with_endpoint(&cfg.endpoint)
            .with_region(&cfg.region)
            .with_bucket_name(&cfg.bucket)
            .with_access_key_id(&cfg.access_key_id)
            .with_secret_access_key(&cfg.secret_access_key)
            .with_virtual_hosted_style_request(false)
            .with_client_options(options)
            .with_retry(retry)
            .build()
            .map_err(|e| anyhow::anyhow!("building the export bucket client: {e}"))
    }

    fn with_request_timeout(
        cfg: &ExportConfig,
        request_timeout: Duration,
    ) -> anyhow::Result<S3Store> {
        Ok(S3Store {
            client: Self::build(cfg, Self::options(cfg, Some(request_timeout)))?,
            reader: Self::build(cfg, Self::options(cfg, None))?,
        })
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
        let got = self.reader.get(&path(key)?).await.map_err(convert)?;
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
    use futures::TryStreamExt;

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
    fn transport_text_reads_only_before_the_server_answer_and_counts_a_5xx() {
        let retried = "Error performing PUT http://b/k in 3s, after 2 retries, max_retries: 2, retry_timeout: 180s  - ";
        for (text, want) in [
            (format!("{retried}HTTP error: error sending request"), true),
            (
                format!("{retried}request or response body error: operation timed out"),
                true,
            ),
            (
                format!("{retried}Server returned non-2xx status code: 503 Service Unavailable: "),
                true,
            ),
            (
                format!("{retried}Server returned non-2xx status code: 502 Bad Gateway: busy"),
                true,
            ),
            // A refusal whose body happens to carry a connection marker is still a refusal of the object.
            (
                "Server returned non-2xx status code: 403 Forbidden: lock timed out".to_string(),
                false,
            ),
            (
                "Server returned non-2xx status code: 404 Not Found: error sending request"
                    .to_string(),
                false,
            ),
            (
                "Server returned error response: <Error>InternalError</Error>".to_string(),
                false,
            ),
            ("Server error".to_string(), false),
            ("access denied".to_string(), false),
        ] {
            assert_eq!(transport_text(&text), want, "{text}");
            let e = StoreError::Other(anyhow::anyhow!(text.clone()));
            assert_eq!(e.is_transport(), want, "{text}");
        }
        assert!(StoreError::Other(anyhow::Error::new(Unreachable)).is_transport());
        assert!(!StoreError::NotFound.is_transport());
    }

    #[test]
    fn keys_with_dot_segments_or_empty_parts_are_refused() {
        assert!(path("p/task/x/y").is_ok());
        assert!(path("p//y").is_err());
    }

    /// Serves each connection with `serve(request_head, stream)`; returns the address and a channel of the request lines seen.
    async fn listener<F, Fut>(
        serve: F,
    ) -> (
        std::net::SocketAddr,
        tokio::sync::mpsc::UnboundedReceiver<String>,
    )
    where
        F: Fn(String, tokio::net::TcpStream) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        use tokio::io::AsyncReadExt;
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let serve = std::sync::Arc::new(serve);
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = l.accept().await else {
                    return;
                };
                let (tx, serve) = (tx.clone(), serve.clone());
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = sock.peek(&mut buf).await.unwrap_or(0);
                    let head = String::from_utf8_lossy(&buf[..n])
                        .lines()
                        .next()
                        .unwrap_or("")
                        .to_string();
                    let _ = tx.send(head.clone());
                    let mut sink = vec![0u8; n];
                    let _ = sock.read_exact(&mut sink).await;
                    serve(head, sock).await;
                });
            }
        });
        (addr, rx)
    }

    #[tokio::test]
    async fn a_plain_http_endpoint_is_allowed_and_requests_reach_the_server() {
        use tokio::io::AsyncWriteExt;
        let (addr, mut seen) = listener(|_, mut s| async move {
            let _ = s
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nETag: \"x\"\r\n\r\n")
                .await;
        })
        .await;
        let store = S3Store::new(&cfg(&format!("http://{addr}"))).unwrap();
        let _ = store.put("p/k", Bytes::from_static(b"x")).await;
        let line = tokio::time::timeout(Duration::from_secs(5), seen.recv())
            .await
            .expect("a request arrived")
            .unwrap();
        assert!(
            line.starts_with("PUT /b/p/k "),
            "path style, no scheme error: {line}"
        );
        let _ = store.get("p/k").await;
        let line = tokio::time::timeout(Duration::from_secs(5), seen.recv())
            .await
            .expect("the get client allows http too")
            .unwrap();
        assert!(line.starts_with("GET /b/p/k "), "{line}");
    }

    #[tokio::test]
    async fn get_has_no_total_timeout_but_put_has() {
        use tokio::io::AsyncWriteExt;
        // Answers a GET with 10 bytes, 5 of them after a pause longer than the (shortened) request timeout; never answers a PUT.
        let (addr, _seen) = listener(|head, mut s| async move {
            if !head.starts_with("GET ") {
                tokio::time::sleep(Duration::from_secs(60)).await;
                return;
            }
            let _ = s
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nhello")
                .await;
            tokio::time::sleep(Duration::from_millis(1500)).await;
            let _ = s.write_all(b"world").await;
            tokio::time::sleep(Duration::from_secs(30)).await;
        })
        .await;
        let store = S3Store::with_request_timeout(
            &cfg(&format!("http://{addr}")),
            Duration::from_millis(400),
        )
        .unwrap();
        let body = store
            .get("p/k")
            .await
            .unwrap()
            .try_collect::<Vec<_>>()
            .await
            .unwrap()
            .concat();
        assert_eq!(
            body, b"helloworld",
            "a body longer than the request timeout is not cut"
        );
        let started = std::time::Instant::now();
        let put = tokio::time::timeout(
            Duration::from_secs(20),
            store.put("p/k", Bytes::from_static(b"x")),
        )
        .await;
        assert!(put.expect("the bounded client gives up by itself").is_err());
        assert!(started.elapsed() < Duration::from_secs(20));
    }
}
