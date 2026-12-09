//! Pod -> workload (plan ruling R5). The reader looks the source pod up by name in the KubeClaw namespace (a flow names the pod
//! and its namespace, and only that namespace's flows are read, so a same-named pod elsewhere is never consulted):
//!
//! 1. the annotation `kubeclaw.io/job-id` holding a UUID -> `workload = <uuid>` (a Job's tool or sandbox pod; an annotation, not a
//!    label, so Cilium does not mint a security identity per Job),
//! 2. else the label `kubeclaw.io/capability` -> `workload = capability:<name>`,
//! 3. else none: the event is recorded unattributed, never guessed.
//!
//! A pod that is already gone (a short Job's pod is deleted within seconds) is unattributed. Answers, "gone" included, are cached
//! for 60 s, at most 4096 of them.
//!
//! Caveat: a flow carries the pod's name, not its UID. If a pod is deleted and another pod of the SAME name is created within the
//! 60 s TTL (a StatefulSet or a hand-named pod; Job pods have random suffixes), the cached answer, attribution or "gone", is
//! served for the new pod until the entry expires.

use async_trait::async_trait;
use std::collections::{BTreeMap, HashMap};
use std::time::Duration;
use tokio::time::Instant;

pub const JOB_ID_ANNOTATION: &str = "kubeclaw.io/job-id";
pub const CAPABILITY_LABEL: &str = "kubeclaw.io/capability";
pub const CACHE_TTL: Duration = Duration::from_secs(60);
pub const CACHE_MAX: usize = 4096;

/// The parts of a pod the attribution reads.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PodMeta {
    pub annotations: BTreeMap<String, String>,
    pub labels: BTreeMap<String, String>,
}

/// Where pods come from: `Ok(None)` is "no such pod", `Err` is "could not ask".
#[async_trait]
pub trait PodSource: Send + Sync {
    async fn get(&self, name: &str) -> Result<Option<PodMeta>, String>;
}

/// The workload a pod stands for, from its metadata alone.
pub fn workload_of(pod: &PodMeta) -> Option<String> {
    if let Some(id) = pod.annotations.get(JOB_ID_ANNOTATION) {
        if let Ok(u) = uuid::Uuid::parse_str(id) {
            return Some(u.to_string());
        }
    }
    pod.labels
        .get(CAPABILITY_LABEL)
        .filter(|n| !n.is_empty())
        .map(|n| format!("capability:{n}"))
}

pub struct Attributor<S> {
    source: S,
    ttl: Duration,
    max: usize,
    cache: HashMap<String, (Instant, Option<String>)>,
}

impl<S: PodSource> Attributor<S> {
    pub fn new(source: S) -> Self {
        Self::with_limits(source, CACHE_TTL, CACHE_MAX)
    }

    pub fn with_limits(source: S, ttl: Duration, max: usize) -> Self {
        Attributor {
            source,
            ttl,
            max,
            cache: HashMap::new(),
        }
    }

    pub fn cached(&self) -> usize {
        self.cache.len()
    }

    /// The workload of pod `name`, from the cache or the source. A lookup that failed is not cached.
    pub async fn workload(&mut self, name: &str) -> Option<String> {
        let now = Instant::now();
        if let Some((at, w)) = self.cache.get(name) {
            if now.saturating_duration_since(*at) < self.ttl {
                return w.clone();
            }
        }
        let w = match self.source.get(name).await {
            Ok(pod) => pod.as_ref().and_then(workload_of),
            Err(e) => {
                eprintln!(
                    "kubeclaw-flow-reader: looking up pod {name}: {e}; the event is unattributed"
                );
                self.cache.remove(name);
                return None;
            }
        };
        self.insert(name, now, w.clone());
        w
    }

    fn insert(&mut self, name: &str, now: Instant, w: Option<String>) {
        if self.cache.len() >= self.max && !self.cache.contains_key(name) {
            let ttl = self.ttl;
            self.cache
                .retain(|_, (at, _)| now.saturating_duration_since(*at) < ttl);
            if self.cache.len() >= self.max {
                if let Some(oldest) = self
                    .cache
                    .iter()
                    .min_by_key(|(_, (at, _))| *at)
                    .map(|(k, _)| k.clone())
                {
                    self.cache.remove(&oldest);
                }
            }
        }
        self.cache.insert(name.to_string(), (now, w));
    }
}

/// The apiserver as a [`PodSource`] (in-cluster ServiceAccount, `get` on pods in one namespace).
pub struct KubePods {
    api: kube::Api<k8s_openapi::api::core::v1::Pod>,
}

impl KubePods {
    pub fn new(client: kube::Client, namespace: &str) -> Self {
        KubePods {
            api: kube::Api::namespaced(client, namespace),
        }
    }
}

#[async_trait]
impl PodSource for KubePods {
    async fn get(&self, name: &str) -> Result<Option<PodMeta>, String> {
        let call = self.api.get_opt(name);
        let pod = tokio::time::timeout(Duration::from_secs(3), call)
            .await
            .map_err(|_| "timed out".to_string())?
            .map_err(|e| e.to_string())?;
        Ok(pod.map(|p| PodMeta {
            annotations: p.metadata.annotations.unwrap_or_default(),
            labels: p.metadata.labels.unwrap_or_default(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    const JOB: &str = "6f2c1d9e-3b1a-4c55-9a52-0d1e2f3a4b5c";

    fn meta(annotations: &[(&str, &str)], labels: &[(&str, &str)]) -> PodMeta {
        let m = |kv: &[(&str, &str)]| {
            kv.iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        };
        PodMeta {
            annotations: m(annotations),
            labels: m(labels),
        }
    }

    #[derive(Clone, Default)]
    struct Fake {
        pods: Arc<Mutex<HashMap<String, PodMeta>>>,
        calls: Arc<Mutex<Vec<String>>>,
        fail: Arc<Mutex<bool>>,
    }

    #[async_trait]
    impl PodSource for Fake {
        async fn get(&self, name: &str) -> Result<Option<PodMeta>, String> {
            self.calls.lock().unwrap().push(name.to_string());
            if *self.fail.lock().unwrap() {
                return Err("boom".into());
            }
            Ok(self.pods.lock().unwrap().get(name).cloned())
        }
    }

    #[test]
    fn attribution_reads_the_job_id_annotation_else_the_capability_label_else_none() {
        assert_eq!(
            workload_of(&meta(&[(JOB_ID_ANNOTATION, JOB)], &[])),
            Some(JOB.into())
        );
        // The annotation wins over the label; an upper-case id is canonicalised.
        let both = meta(
            &[(JOB_ID_ANNOTATION, &JOB.to_uppercase())],
            &[(CAPABILITY_LABEL, "rag")],
        );
        assert_eq!(workload_of(&both), Some(JOB.into()));
        assert_eq!(
            workload_of(&meta(&[], &[(CAPABILITY_LABEL, "rag")])),
            Some("capability:rag".into())
        );
        // A job id that is not a UUID is not trusted: the label, else nothing.
        assert_eq!(
            workload_of(&meta(
                &[(JOB_ID_ANNOTATION, "not-a-uuid")],
                &[(CAPABILITY_LABEL, "rag")]
            )),
            Some("capability:rag".into())
        );
        assert_eq!(
            workload_of(&meta(&[(JOB_ID_ANNOTATION, "not-a-uuid")], &[])),
            None
        );
        // The job id as a LABEL is not read (R1), nor is an unrelated one.
        assert_eq!(
            workload_of(&meta(&[], &[(JOB_ID_ANNOTATION, JOB), ("app", "x")])),
            None
        );
        assert_eq!(workload_of(&meta(&[], &[(CAPABILITY_LABEL, "")])), None);
    }

    #[tokio::test(start_paused = true)]
    async fn a_missing_pod_is_unattributed() {
        let fake = Fake::default();
        let mut a = Attributor::new(fake.clone());
        assert_eq!(a.workload("gone-pod").await, None);
        // Gone is cached for the TTL (a flow burst from a deleted pod costs one lookup) ...
        assert_eq!(a.workload("gone-pod").await, None);
        assert_eq!(fake.calls.lock().unwrap().len(), 1);
        // ... and an API error is unattributed too but not cached.
        *fake.fail.lock().unwrap() = true;
        assert_eq!(a.workload("other").await, None);
        assert_eq!(a.workload("other").await, None);
        assert_eq!(fake.calls.lock().unwrap().len(), 3);
        assert_eq!(a.cached(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn pod_cache_ttl_and_bound() {
        let fake = Fake::default();
        fake.pods
            .lock()
            .unwrap()
            .insert("p".into(), meta(&[(JOB_ID_ANNOTATION, JOB)], &[]));
        let mut a = Attributor::with_limits(fake.clone(), Duration::from_secs(60), 3);
        assert_eq!(a.workload("p").await, Some(JOB.into()));
        tokio::time::sleep(Duration::from_secs(59)).await;
        assert_eq!(a.workload("p").await, Some(JOB.into()));
        assert_eq!(
            fake.calls.lock().unwrap().len(),
            1,
            "served from the cache inside the TTL"
        );
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(a.workload("p").await, Some(JOB.into()));
        assert_eq!(
            fake.calls.lock().unwrap().len(),
            2,
            "looked up again after the TTL"
        );
        // The bound: a flood of distinct pods never grows the cache past it, evicting the oldest first.
        for i in 0..100 {
            tokio::time::sleep(Duration::from_millis(10)).await;
            a.workload(&format!("flood-{i}")).await;
            assert!(a.cached() <= 3);
        }
        let before = fake.calls.lock().unwrap().len();
        a.workload("flood-99").await;
        assert_eq!(
            fake.calls.lock().unwrap().len(),
            before,
            "the newest entry survived"
        );
        a.workload("p").await;
        assert_eq!(
            fake.calls.lock().unwrap().len(),
            before + 1,
            "the oldest was evicted"
        );
    }
}
