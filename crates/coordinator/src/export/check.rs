//! The operator's client-compatibility check (`kubeclaw-coordinator export-check`): runs, against the configured bucket, every call
//! the export makes, and reports one line per call. It touches no database row and leaves nothing behind when it passes.

use super::store::{ExportStore, StoreError};
use super::Exports;
use bytes::Bytes;
use futures::TryStreamExt;
use sha2::{Digest, Sha256};
use uuid::Uuid;

const SMALL: usize = 1024;
const FIRST_PART: usize = 8 * 1024 * 1024;

/// One reported call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    pub call: &'static str,
    pub error: Option<String>,
}

impl std::fmt::Display for Line {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.error {
            None => write!(f, "{} ok", self.call),
            Some(e) => write!(f, "{} failed: {e}", self.call),
        }
    }
}

struct Report(Vec<Line>);

impl Report {
    fn record<T>(&mut self, call: &'static str, r: Result<T, impl std::fmt::Display>) -> Option<T> {
        match r {
            Ok(v) => {
                self.0.push(Line { call, error: None });
                Some(v)
            }
            Err(e) => {
                self.0.push(Line {
                    call,
                    error: Some(e.to_string()),
                });
                None
            }
        }
    }
}

fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
        .collect()
}

async fn read_back(store: &dyn ExportStore, key: &str) -> Result<Vec<u8>, StoreError> {
    Ok(store
        .get(key)
        .await?
        .try_collect::<Vec<Bytes>>()
        .await?
        .concat())
}

async fn small_object(store: &dyn ExportStore, key: &str, report: &mut Report) {
    let body = pattern(SMALL, 1);
    if report
        .record("put", store.put(key, Bytes::from(body.clone())).await)
        .is_none()
    {
        return;
    }
    let got = read_back(store, key).await;
    let same = got.map(|g| g == body);
    report.record(
        "get",
        same.and_then(|ok| {
            if ok {
                Ok(())
            } else {
                Err(StoreError::Other(anyhow::anyhow!(
                    "the bytes read back differ"
                )))
            }
        }),
    );
}

async fn two_parts(store: &dyn ExportStore, key: &str, report: &mut Report) {
    let (a, b) = (pattern(FIRST_PART, 2), pattern(SMALL, 3));
    let Some(id) = report.record("create_multipart", store.create_multipart(key).await) else {
        return;
    };
    let t0 = store.upload_part(key, &id, 0, Bytes::from(a.clone())).await;
    let t1 = store.upload_part(key, &id, 1, Bytes::from(b.clone())).await;
    let tags = match (t0, t1) {
        (Ok(x), Ok(y)) => {
            report.record::<()>("upload_part", Ok::<(), String>(()));
            vec![x, y]
        }
        (x, y) => {
            let e = x
                .err()
                .or(y.err())
                .map(|e| e.to_string())
                .unwrap_or_default();
            report.record::<()>("upload_part", Err(e));
            let _ = store.abort_multipart(key, &id).await;
            return;
        }
    };
    if report
        .record(
            "complete_multipart",
            store.complete_multipart(key, &id, tags).await,
        )
        .is_none()
    {
        let _ = store.abort_multipart(key, &id).await;
        return;
    }
    let want = Sha256::digest([a, b].concat());
    let got = read_back(store, key)
        .await
        .map(|g| Sha256::digest(&g) == want);
    report.record(
        "get_multipart",
        got.and_then(|ok| {
            if ok {
                Ok(())
            } else {
                Err(StoreError::Other(anyhow::anyhow!(
                    "the sha256 read back differs"
                )))
            }
        }),
    );
}

async fn abort_one(store: &dyn ExportStore, key: &str, report: &mut Report) {
    let Some(id) = report.record(
        "create_multipart_for_abort",
        store.create_multipart(key).await,
    ) else {
        return;
    };
    report.record("abort_multipart", store.abort_multipart(key, &id).await);
}

/// Runs the check; the bool is true only when every call passed.
pub async fn run(exports: &Exports, replica: Uuid) -> (Vec<Line>, bool) {
    let store = exports.store.as_ref();
    let base = format!("{}/check/{}", exports.config.prefix, Uuid::new_v4());
    let (small, multi, aborted, missing) = (
        format!("{base}/small"),
        format!("{base}/multi"),
        format!("{base}/aborted"),
        format!("{base}/missing"),
    );
    let mut report = Report(Vec::new());
    let up = exports.probe(replica).await;
    report.record(
        "probe",
        if up {
            Ok(())
        } else {
            Err("the bucket did not accept a write and delete")
        },
    );
    if up {
        small_object(store, &small, &mut report).await;
        two_parts(store, &multi, &mut report).await;
        abort_one(store, &aborted, &mut report).await;
    }
    for key in [&small, &multi] {
        report.record("delete", store.delete(key).await);
    }
    report.record("delete_missing", store.delete(&missing).await);
    let ok = report.0.iter().all(|l| l.error.is_none());
    (report.0, ok)
}

/// `kubeclaw-coordinator export-check`: the configured bucket, one `<call> ok|failed: <error>` line per call on stdout; an error (so a
/// non-zero exit) unless every call passed.
pub async fn run_cli() -> anyhow::Result<()> {
    let Some(config) = super::ExportConfig::from_lookup(&|k| std::env::var_os(k))? else {
        anyhow::bail!(
            "{} is not true; nothing to check",
            super::config::EXPORTS_VAR
        );
    };
    let store = std::sync::Arc::new(super::store::S3Store::new(&config)?);
    let exports = Exports::new(config, store);
    let (lines, ok) = run(&exports, Uuid::new_v4()).await;
    for line in &lines {
        println!("{line}");
    }
    if !ok {
        anyhow::bail!("export-check failed");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::export::memory::MemoryStore;
    use crate::export::ExportConfig;
    use std::sync::Arc;

    fn exports(store: Arc<MemoryStore>) -> Arc<Exports> {
        let cfg = ExportConfig {
            endpoint: "https://s3.example.com".into(),
            region: "r".into(),
            bucket: "b".into(),
            prefix: "pre".into(),
            access_key_id: "k".into(),
            secret_access_key: "s".into(),
            file_max_bytes: 1 << 30,
            task_max_bytes: 1 << 30,
            principal_max_bytes: 0,
            total_max_bytes: 0,
            retain: std::time::Duration::from_secs(3600),
        };
        Exports::new(cfg, store)
    }

    #[tokio::test]
    async fn a_healthy_store_passes_every_call_and_is_left_empty() {
        let store = Arc::new(MemoryStore::new());
        let (lines, ok) = run(&exports(store.clone()), Uuid::nil()).await;
        assert!(ok, "{lines:?}");
        let text: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
        assert!(text.iter().all(|l| l.contains(" ok")), "{text:?}");
        for call in [
            "probe",
            "put",
            "get",
            "create_multipart",
            "upload_part",
            "complete_multipart",
            "get_multipart",
            "abort_multipart",
            "delete",
            "delete_missing",
        ] {
            assert!(
                text.iter().any(|l| l.starts_with(&format!("{call} "))),
                "{call}: {text:?}"
            );
        }
        assert!(store.objects().is_empty());
        assert_eq!(store.open_uploads(), 0);
    }

    #[tokio::test]
    async fn a_failing_probe_stops_the_check() {
        let store = Arc::new(MemoryStore::new());
        store.fail_next("put");
        let (lines, ok) = run(&exports(store.clone()), Uuid::nil()).await;
        assert!(!ok);
        assert_eq!(lines[0].call, "probe");
        assert!(lines[0].error.is_some());
        assert!(!lines.iter().any(|l| l.call == "get"), "{lines:?}");
    }

    #[tokio::test]
    async fn a_failing_call_is_reported_and_fails_the_check() {
        for op in ["complete", "abort", "get"] {
            let store = Arc::new(MemoryStore::new());
            store.fail_next(op);
            let (lines, ok) = run(&exports(store.clone()), Uuid::nil()).await;
            assert!(!ok, "{op}: {lines:?}");
            assert!(
                lines
                    .iter()
                    .any(|l| l.error.as_deref().is_some_and(|e| e.contains("injected"))),
                "{op}: {lines:?}"
            );
            if op != "abort" {
                assert_eq!(store.open_uploads(), 0, "{op}: nothing left open");
            }
        }
    }
}
