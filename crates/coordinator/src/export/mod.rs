//! Run file export: files a warm-sandbox call leaves in `/work/out` are moved to an S3-compatible bucket and read back later.
//! This module holds the configuration, the bucket wrapper, the `Exports` service the turn loop and the routes share, and the
//! operator check; the move pipeline and the read routes build on it.

pub mod check;
pub mod config;
pub mod memory;
pub mod metrics;
pub mod protocol;
pub mod serve;
pub mod store;
pub mod upload;

use crate::turn::{TurnContext, TurnKind};
use kubeclaw_store::run_export::Anchor;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use uuid::Uuid;

pub use config::ExportConfig;
pub use store::{ExportStore, PartTag, StoreError, Unreachable};

/// The deadline of one probe.
pub const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
/// How often the bucket is probed again.
pub const PROBE_EVERY: std::time::Duration = std::time::Duration::from_secs(60);
/// Concurrent pod-to-bucket transfers per replica.
pub const MAX_TRANSFERS: usize = 4;
/// Concurrent content reads per replica, and per capability or user.
pub const MAX_READS: usize = 8;
pub const MAX_READS_PER_KEY: usize = 2;

/// The bucket key of an export: `<prefix>/task/<uuid>/<id>`, `<prefix>/run/<uuid>/<id>` or `<prefix>/turn/<sha256 hex of the turn id>/<id>`.
/// The file name never reaches the bucket.
pub fn object_key(prefix: &str, anchor: &Anchor, id: Uuid) -> String {
    match anchor {
        Anchor::Task(t) => format!("{prefix}/task/{t}/{id}"),
        Anchor::Run(r) => format!("{prefix}/run/{r}/{id}"),
        Anchor::Turn(turn) => format!(
            "{prefix}/turn/{}/{id}",
            hex::encode(Sha256::digest(turn.as_bytes()))
        ),
    }
}

/// Pins the bucket client's own logging to `warn` (it logs request URLs and retries at info and debug) unless the directives already name
/// it.
pub fn quiet_object_store(
    targets: tracing_subscriber::filter::Targets,
) -> tracing_subscriber::filter::Targets {
    if targets.iter().any(|(t, _)| t.starts_with("object_store")) {
        return targets;
    }
    targets.with_target("object_store", tracing::Level::WARN)
}

/// What the files of a call made under `ctx` are filed under: the task whose resources the run uses, else the run, else the turn.
pub fn anchor_of(ctx: &TurnContext) -> Anchor {
    match ctx.kind {
        TurnKind::AgentRun {
            scope_task: Some(t),
            ..
        } => Anchor::Task(t),
        TurnKind::AgentRun {
            run,
            scope_task: None,
            ..
        } => Anchor::Run(run),
        _ => Anchor::Turn(ctx.turn_id.0.clone()),
    }
}

#[derive(Default)]
struct ReadState {
    total: usize,
    per_key: HashMap<String, usize>,
}

/// One admitted content read; released on drop.
pub struct ReadPermit {
    state: Arc<Mutex<ReadState>>,
    key: String,
}

impl std::fmt::Debug for ReadPermit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReadPermit").finish_non_exhaustive()
    }
}

impl Drop for ReadPermit {
    fn drop(&mut self) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.total = s.total.saturating_sub(1);
        if let Some(n) = s.per_key.get_mut(&self.key) {
            *n -= 1;
            if *n == 0 {
                s.per_key.remove(&self.key);
            }
        }
    }
}

/// The export service one process shares: its settings, the bucket, the availability flag and the transfer and read bounds.
pub struct Exports {
    pub config: ExportConfig,
    pub store: Arc<dyn ExportStore>,
    available: AtomicBool,
    transfers: Arc<tokio::sync::Semaphore>,
    reads: Arc<Mutex<ReadState>>,
    /// The content routes' no-progress watchdog ([`serve::NO_PROGRESS`]; tests shorten it).
    no_progress: std::time::Duration,
}

impl std::fmt::Debug for Exports {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Exports")
            .field("config", &self.config)
            .field("available", &self.available())
            .finish_non_exhaustive()
    }
}

impl Exports {
    /// Starts available; the wiring probes once before serving and records the answer.
    pub fn new(config: ExportConfig, store: Arc<dyn ExportStore>) -> Arc<Exports> {
        Self::with_no_progress(config, store, serve::NO_PROGRESS)
    }

    /// [`Exports::new`] with another no-progress window for content reads (tests; production: [`serve::NO_PROGRESS`]).
    pub fn with_no_progress(
        config: ExportConfig,
        store: Arc<dyn ExportStore>,
        no_progress: std::time::Duration,
    ) -> Arc<Exports> {
        Arc::new(Exports {
            config,
            store,
            available: AtomicBool::new(true),
            transfers: Arc::new(tokio::sync::Semaphore::new(MAX_TRANSFERS)),
            reads: Arc::new(Mutex::new(ReadState::default())),
            no_progress,
        })
    }

    /// How long a content read may make no progress before it is ended.
    pub fn no_progress(&self) -> std::time::Duration {
        self.no_progress
    }

    /// Whether the last probe reached the bucket.
    pub fn available(&self) -> bool {
        self.available.load(Ordering::Relaxed)
    }

    pub fn set_available(&self, up: bool) {
        self.available.store(up, Ordering::Relaxed);
        metrics::set_available(up);
    }

    /// There is no HeadBucket in the client, so the probe is a zero-byte put and a delete of `<prefix>/probe/<replica>`: it also proves
    /// write and delete rights. Records the answer in the availability flag and the gauge.
    /// Bounded by [`PROBE_TIMEOUT`] (a bucket that accepts the connection and never answers is unavailable, not a stalled startup).
    pub async fn probe(&self, replica: Uuid) -> bool {
        self.probe_within(replica, PROBE_TIMEOUT).await
    }

    async fn probe_within(&self, replica: Uuid, deadline: std::time::Duration) -> bool {
        let key = format!("{}/probe/{replica}", self.config.prefix);
        let attempt = async {
            self.store.put(&key, bytes::Bytes::new()).await?;
            self.store.delete(&key).await
        };
        let up = matches!(tokio::time::timeout(deadline, attempt).await, Ok(Ok(())));
        // Only the transition is logged, and never the store's error text (it can carry a response body); `export-check` shows the cause.
        if up != self.available() {
            if up {
                tracing::info!("export bucket probe succeeded; exports are available");
            } else {
                tracing::error!("export bucket probe failed or timed out; exports are unavailable");
            }
        }
        self.set_available(up);
        up
    }

    pub fn transfers(&self) -> &Arc<tokio::sync::Semaphore> {
        &self.transfers
    }

    /// Admits a content read for `key` (a capability or user), or `None` at 8 in flight or 2 for that key.
    pub fn try_read(&self, key: &str) -> Option<ReadPermit> {
        let mut s = self.reads.lock().unwrap_or_else(|e| e.into_inner());
        if s.total >= MAX_READS || s.per_key.get(key).copied().unwrap_or(0) >= MAX_READS_PER_KEY {
            return None;
        }
        s.total += 1;
        *s.per_key.entry(key.to_string()).or_default() += 1;
        Some(ReadPermit {
            state: self.reads.clone(),
            key: key.to_string(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::{ConversationId, TurnId};

    fn ctx(kind: TurnKind) -> TurnContext {
        TurnContext {
            started_via: None,
            kind,
            native_identity: None,
            native_message_id: None,
            origin: Default::default(),
            conversation: ConversationId(Uuid::new_v4()),
            principal: kubeclaw_store::PrincipalId(Uuid::new_v4()),
            channel_instance: "chan".into(),
            conversation_ref: "conv".into(),
            turn_id: TurnId("turn-7".into()),
        }
    }

    fn run(scope_task: Option<Uuid>) -> TurnKind {
        TurnKind::AgentRun {
            run: Uuid::from_u128(9),
            user_present: false,
            depth: 0,
            nest: false,
            scope_task,
            budget_root: None,
        }
    }

    fn config() -> ExportConfig {
        ExportConfig {
            endpoint: "https://s3.example.com".into(),
            region: "r".into(),
            bucket: "b".into(),
            prefix: "pre".into(),
            access_key_id: "k".into(),
            secret_access_key: "zzz-secret-zzz".into(),
            file_max_bytes: 1 << 30,
            task_max_bytes: 1 << 30,
            principal_max_bytes: 0,
            total_max_bytes: 0,
            retain: std::time::Duration::from_secs(3600),
        }
    }

    #[test]
    fn object_store_logging_is_pinned_to_warn_unless_named() {
        use tracing_subscriber::filter::Targets;
        let t = quiet_object_store("debug".parse::<Targets>().unwrap());
        assert!(!t.would_enable("object_store::client::retry", &tracing::Level::INFO));
        assert!(t.would_enable("object_store::client::retry", &tracing::Level::WARN));
        assert!(t.would_enable("kubeclaw_coordinator", &tracing::Level::DEBUG));
        let named = quiet_object_store("info,object_store=debug".parse::<Targets>().unwrap());
        assert!(named.would_enable("object_store::aws", &tracing::Level::DEBUG));
    }

    /// The export bucket client (object_store's own reqwest) is the only client that may trust the operating system's roots; every
    /// client the coordinator builds itself stays on the bundled roots.
    #[test]
    fn reqwest_clients_trust_webpki_roots_only() {
        fn walk(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            for e in std::fs::read_dir(dir).unwrap() {
                let p = e.unwrap().path();
                if p.is_dir() {
                    walk(&p, out);
                } else if p.extension().is_some_and(|x| x == "rs") {
                    out.push(p);
                }
            }
        }
        let mut files = Vec::new();
        walk(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
            &mut files,
        );
        let needle = ["reqwest::Client", "::builder()"].concat();
        let (mut sites, mut bad) = (0, Vec::new());
        for f in files {
            let text = std::fs::read_to_string(&f).unwrap();
            for (at, _) in text.match_indices(&needle) {
                if text[..at].trim_end().ends_with("let needle =") || f.ends_with("export/mod.rs") {
                    continue;
                }
                sites += 1;
                if !text[at + needle.len()..]
                    .trim_start()
                    .starts_with(".tls_built_in_native_certs(false)")
                {
                    bad.push(format!("{}", f.display()));
                }
            }
        }
        assert!(sites >= 10, "the scan found only {sites} builder sites");
        assert!(
            bad.is_empty(),
            "client builders that do not turn native roots off: {bad:?}"
        );
    }

    #[test]
    fn object_keys_follow_the_scheme() {
        let id = Uuid::from_u128(1);
        let t = Uuid::from_u128(2);
        assert_eq!(
            object_key("p", &Anchor::Task(t), id),
            format!("p/task/{t}/{id}")
        );
        assert_eq!(
            object_key("p", &Anchor::Run(t), id),
            format!("p/run/{t}/{id}")
        );
        let key = object_key("p", &Anchor::Turn("turn-7".into()), id);
        let digest = hex::encode(Sha256::digest(b"turn-7"));
        assert_eq!(digest.len(), 64);
        assert_eq!(key, format!("p/turn/{digest}/{id}"));
        assert!(!key.contains("turn-7"));
    }

    #[test]
    fn anchor_of_each_context_kind() {
        let t = Uuid::from_u128(5);
        assert_eq!(anchor_of(&ctx(run(Some(t)))), Anchor::Task(t));
        assert_eq!(anchor_of(&ctx(run(None))), Anchor::Run(Uuid::from_u128(9)));
        for kind in [TurnKind::Inbound, TurnKind::Scheduled, TurnKind::TaskResult] {
            assert_eq!(
                anchor_of(&ctx(kind)),
                Anchor::Turn("turn-7".into()),
                "{kind:?}"
            );
        }
    }

    #[test]
    fn read_permits_are_8_total_and_2_per_key() {
        let e = Exports::new(config(), Arc::new(memory::MemoryStore::new()));
        let a1 = e.try_read("a").unwrap();
        let _a2 = e.try_read("a").unwrap();
        assert!(e.try_read("a").is_none(), "third for one key");
        drop(a1);
        let _a3 = e.try_read("a").expect("a released permit frees the key");
        let held: Vec<_> = ["b", "b", "c", "c", "d", "d"]
            .iter()
            .map(|k| e.try_read(k).unwrap())
            .collect();
        assert!(e.try_read("e").is_none(), "9th in flight");
        drop(held);
        assert!(e.try_read("e").is_some());
        assert_eq!(e.transfers().available_permits(), MAX_TRANSFERS);
    }

    #[tokio::test]
    async fn probe_puts_and_deletes_and_records_availability() {
        let store = Arc::new(memory::MemoryStore::new());
        let e = Exports::new(config(), store.clone());
        let replica = Uuid::from_u128(3);
        assert!(e.probe(replica).await);
        assert_eq!(store.calls(), ["put", "delete"]);
        assert!(store.objects().is_empty(), "the probe object is removed");
        assert!(e.available());
        store.fail_next("put");
        assert!(!e.probe(replica).await);
        assert!(!e.available());
        store.fail_next("delete");
        assert!(
            !e.probe(replica).await,
            "a delete that fails is unavailable too"
        );
        assert!(e.probe(replica).await);
        assert!(e.available());
    }

    #[tokio::test]
    async fn a_hanging_bucket_is_unavailable_within_the_probe_deadline() {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        // Accepts and never answers.
        let held = tokio::spawn(async move {
            let mut socks = Vec::new();
            while let Ok((s, _)) = l.accept().await {
                socks.push(s);
            }
        });
        let mut cfg = config();
        cfg.endpoint = format!("http://{addr}");
        let e = Exports::new(cfg.clone(), Arc::new(store::S3Store::new(&cfg).unwrap()));
        let started = std::time::Instant::now();
        assert!(
            !e.probe_within(Uuid::nil(), std::time::Duration::from_millis(500))
                .await
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        assert!(!e.available());
        held.abort();
    }

    #[test]
    fn the_secret_is_not_in_exports_debug() {
        let e = Exports::new(config(), Arc::new(memory::MemoryStore::new()));
        assert!(!format!("{e:?}").contains("zzz-secret-zzz"));
    }
}
