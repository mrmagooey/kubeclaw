//! The API calls behind per-task NetworkPolicies (docs/specs/2026-12-24-v2-task-target-scope.md): ensure (create, on a
//! 409 compare the hash annotation and replace a different one), list, delete with a name guard, the 60 s ensure cache and the metrics.
//! `scope_policy` builds the objects; nothing here builds one.
//!
//! Every call decides from the real API answer. A failed or forbidden call is an `Err` that is never cached, and the caller must not
//! start the pod: there is no "ensured" state other than a successful answer from the API server within the last 60 s.

use super::scope_policy::{
    parse_policy_name, PolicySet, ANNOTATION_HASH, LABEL_MANAGED_BY, LABEL_SCOPE,
    LABEL_SCOPE_POLICY,
};
use super::*;
use crate::jobs::{TaskPolicy, TaskPolicyKind};
use kubeclaw_metrics::{CounterVec, Gauge};
use std::collections::HashMap;
use std::time::Instant;
use uuid::Uuid;

/// Each API call is abandoned (and counted as an error) after this long.
const POLICY_CALL_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a successful ensure of `(root, hash, dns)` is reused.
pub(crate) const ENSURE_TTL: Duration = Duration::from_secs(60);
/// The selector of the policies this module manages.
const POLICY_SELECTOR: &str = "app.kubernetes.io/managed-by=kubeclaw,kubeclaw.io/task-scope";
/// A create that finds the object gone again (a concurrent delete) or replaced (a concurrent ensure) is retried this many times.
const MAX_ATTEMPTS: usize = 3;

static OPS: CounterVec = CounterVec::new(
    "kubeclaw_task_network_policy_ops_total",
    "Per-task NetworkPolicy API operations by op (create, delete, replace, list) and outcome (ok, exists, error).",
    &["op", "outcome"],
);

static ACTIVE: Gauge = Gauge::new(
    "kubeclaw_task_network_policies_active",
    "Per-task NetworkPolicies in the namespace at the last sweep.",
);

fn record(op: &str, outcome: &str) {
    OPS.inc(&[op, outcome]);
}

/// Appends both families, every op/outcome series present, for `metrics::render_all`.
pub fn render(out: &mut String) {
    for op in ["create", "delete", "replace", "list"] {
        for outcome in ["ok", "exists", "error"] {
            OPS.with(&[op, outcome]);
        }
    }
    OPS.render(out);
    ACTIVE.render(out);
}

/// Sets `kubeclaw_task_network_policies_active` (the sweep, after its list).
pub(crate) fn set_active(n: usize) {
    ACTIVE.set(n as f64);
}

/// True when `e` (from `task_policy_ensure`, `task_policies` or `task_policy_delete`) is the API server answering 403: the
/// `task-network-policies` component is not installed. The caller refuses the call; it never runs the pod without the policy.
pub fn policy_forbidden(e: &anyhow::Error) -> bool {
    e.chain().any(
        |c| matches!(c.downcast_ref::<kube::Error>(), Some(kube::Error::Api(a)) if a.code == 403),
    )
}

/// The ensure cache: a root's `(hash, dns)` was ensured at this instant. The key includes the dns flag because the hash does not
/// cover it: a later `dns: cluster` pod of the same root must still create the DNS policy.
#[derive(Default)]
pub(crate) struct EnsureCache {
    seen: std::sync::Mutex<HashMap<(Uuid, String, bool), Instant>>,
}

impl EnsureCache {
    fn fresh(&self, key: &(Uuid, String, bool), now: Instant) -> bool {
        let seen = self.seen.lock().unwrap();
        seen.get(key)
            .is_some_and(|at| now.saturating_duration_since(*at) < ENSURE_TTL)
    }

    fn put(&self, key: (Uuid, String, bool), now: Instant) {
        let mut seen = self.seen.lock().unwrap();
        seen.retain(|_, at| now.saturating_duration_since(*at) < ENSURE_TTL);
        seen.insert(key, now);
    }

    /// Forgets everything known about `root` (after an error or a delete).
    fn forget(&self, root: Uuid) {
        self.seen.lock().unwrap().retain(|(r, _, _), _| *r != root);
    }
}

async fn call<T>(
    what: &str,
    f: impl std::future::Future<Output = Result<T, kube::Error>>,
) -> Result<T, CallError> {
    match timeout(POLICY_CALL_TIMEOUT, f).await {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(CallError::Api(e, what.to_string())),
        Err(_) => Err(CallError::TimedOut(what.to_string())),
    }
}

enum CallError {
    Api(kube::Error, String),
    TimedOut(String),
}

impl CallError {
    fn code(&self) -> Option<u16> {
        match self {
            CallError::Api(kube::Error::Api(a), _) => Some(a.code),
            _ => None,
        }
    }

    fn into_anyhow(self) -> anyhow::Error {
        match self {
            CallError::Api(e, what) => anyhow::Error::new(e).context(what),
            CallError::TimedOut(what) => {
                anyhow::anyhow!("{what}: timed out after {}s", POLICY_CALL_TIMEOUT.as_secs())
            }
        }
    }
}

fn hash_of(np: &NetworkPolicy) -> Option<&str> {
    np.metadata
        .annotations
        .as_ref()?
        .get(ANNOTATION_HASH)
        .map(String::as_str)
}

fn label_of<'a>(np: &'a NetworkPolicy, key: &str) -> Option<&'a str> {
    np.metadata.labels.as_ref()?.get(key).map(String::as_str)
}

/// Whether `np` is one this module owns: labelled `managed-by=kubeclaw` and with the task-scope label of `root`.
fn is_ours(np: &NetworkPolicy, root: Uuid) -> bool {
    label_of(np, LABEL_MANAGED_BY) == Some("kubeclaw")
        && label_of(np, LABEL_SCOPE) == Some(root.to_string().as_str())
}

impl K8sJobRunner {
    fn policy_api(&self) -> Api<NetworkPolicy> {
        Api::namespaced(self.client.clone(), &self.namespace)
    }

    /// `JobRunner::task_policy_ensure`, with the clock a parameter.
    pub(super) async fn ensure_policies_at(
        &self,
        root: Uuid,
        set: &PolicySet,
        now: Instant,
    ) -> anyhow::Result<()> {
        let key = (root, set.hash.clone(), set.dns.is_some());
        if set.egress.is_none() && set.dns.is_none() {
            return Ok(());
        }
        if self.policy_cache.fresh(&key, now) {
            return Ok(());
        }
        let api = self.policy_api();
        for np in set.egress.iter().chain(set.dns.iter()) {
            if let Err(e) = self.ensure_one(&api, root, np, &set.hash).await {
                self.policy_cache.forget(root);
                return Err(e);
            }
        }
        self.policy_cache.put(key, now);
        Ok(())
    }

    async fn ensure_one(
        &self,
        api: &Api<NetworkPolicy>,
        root: Uuid,
        np: &NetworkPolicy,
        hash: &str,
    ) -> anyhow::Result<()> {
        let name = np
            .metadata
            .name
            .clone()
            .ok_or_else(|| anyhow::anyhow!("a network policy without a name"))?;
        let mut replaced = false;
        for _ in 0..MAX_ATTEMPTS {
            match call(
                &format!("creating network policy {name}"),
                api.create(&PostParams::default(), np),
            )
            .await
            {
                Ok(_) => {
                    record(if replaced { "replace" } else { "create" }, "ok");
                    return Ok(());
                }
                Err(e) if e.code() == Some(409) => {}
                Err(e) => {
                    record(if replaced { "replace" } else { "create" }, "error");
                    return Err(e.into_anyhow());
                }
            }
            // Something is there: the same policy (another replica, or a pod of the same root a moment ago) or a stale one.
            let existing =
                match call(&format!("reading network policy {name}"), api.get(&name)).await {
                    Ok(o) => o,
                    Err(e) if e.code() == Some(404) => continue,
                    Err(e) => {
                        record("create", "error");
                        return Err(e.into_anyhow());
                    }
                };
            // A `kc-task-<root>` object that is not ours is refused whatever its annotation says: an equal hash on a foreign
            // object proves nothing about its spec, and it must never count as "exists" (or be replaced).
            if !is_ours(&existing, root) {
                record("replace", "error");
                anyhow::bail!("network policy {name} exists and is not managed by kubeclaw for this task; leaving it alone");
            }
            if hash_of(&existing) == Some(hash) {
                record("create", "exists");
                return Ok(());
            }
            let params =
                DeleteParams {
                    preconditions: existing.metadata.uid.clone().map(|uid| {
                        kube::api::Preconditions {
                            uid: Some(uid),
                            resource_version: None,
                        }
                    }),
                    ..DeleteParams::default()
                };
            match call(
                &format!("deleting stale network policy {name}"),
                api.delete(&name, &params),
            )
            .await
            {
                Ok(_) => replaced = true,
                Err(e) if e.code() == Some(404) => replaced = true,
                // The uid precondition failed: another replica or the sweep replaced the object since the read. Look again.
                Err(e) if e.code() == Some(409) => {}
                Err(e) => {
                    record("replace", "error");
                    return Err(e.into_anyhow());
                }
            }
        }
        record(if replaced { "replace" } else { "create" }, "error");
        anyhow::bail!(
            "network policy {name} kept changing under us; giving up after {MAX_ATTEMPTS} attempts"
        )
    }

    /// `JobRunner::task_policies`.
    pub(super) async fn list_policies(&self) -> anyhow::Result<Vec<TaskPolicy>> {
        let list = call(
            "listing task network policies",
            self.policy_api()
                .list(&ListParams::default().labels(POLICY_SELECTOR)),
        )
        .await;
        match list {
            Ok(l) => {
                record("list", "ok");
                Ok(l.items.iter().filter_map(policy_of).collect())
            }
            Err(e) => {
                record("list", "error");
                Err(e.into_anyhow())
            }
        }
    }

    /// `JobRunner::task_policy_delete`.
    pub(super) async fn delete_policy(&self, name: &str) -> anyhow::Result<()> {
        let Some((root, _)) = parse_policy_name(name) else {
            anyhow::bail!("refusing to delete '{name}': not a per-task network policy name");
        };
        // Whatever happens next, the next ensure of this root must ask the API server again.
        self.policy_cache.forget(root);
        let api = self.policy_api();
        let existing = match call(&format!("reading network policy {name}"), api.get(name)).await {
            Ok(o) => o,
            Err(e) if e.code() == Some(404) => return Ok(()),
            Err(e) => {
                record("delete", "error");
                return Err(e.into_anyhow());
            }
        };
        if !is_ours(&existing, root) {
            tracing::warn!(policy = name, "a network policy with a per-task name is not managed by kubeclaw for that task; leaving it alone");
            return Ok(());
        }
        let params = DeleteParams {
            preconditions: existing
                .metadata
                .uid
                .clone()
                .map(|uid| kube::api::Preconditions {
                    uid: Some(uid),
                    resource_version: None,
                }),
            ..DeleteParams::default()
        };
        match call(
            &format!("deleting network policy {name}"),
            api.delete(name, &params),
        )
        .await
        {
            Ok(_) => {
                record("delete", "ok");
                Ok(())
            }
            Err(e) if e.code() == Some(404) => {
                record("delete", "ok");
                Ok(())
            }
            Err(e) => {
                record("delete", "error");
                Err(e.into_anyhow())
            }
        }
    }
}

fn policy_of(np: &NetworkPolicy) -> Option<TaskPolicy> {
    Some(TaskPolicy {
        name: np.metadata.name.clone()?,
        root: label_of(np, LABEL_SCOPE).and_then(|v| Uuid::parse_str(v).ok()),
        kind: match label_of(np, LABEL_SCOPE_POLICY) {
            Some("egress") => TaskPolicyKind::Egress,
            Some("dns") => TaskPolicyKind::Dns,
            _ => TaskPolicyKind::Unknown,
        },
        hash: hash_of(np).map(str::to_string),
    })
}

#[cfg(test)]
mod tests {
    use super::super::background::background_tests::{path_of, route_client, runner, status_json};
    use super::super::scope_policy::{build, policy_names};
    use super::*;
    use kubeclaw_broker::TargetScope;
    use serde_json::{json, Value};
    use std::sync::{Arc, Mutex as StdMutex};

    const ROOT: Uuid = Uuid::from_u128(0x77);

    /// The counters are process-wide: every lib test that makes a policy API call (or reads the counters) holds the one shared lock.
    async fn serial() -> tokio::sync::MutexGuard<'static, ()> {
        crate::target_scope_metrics::COUNTERS.lock().await
    }

    fn set(dns: bool) -> PolicySet {
        let scope =
            TargetScope::parse(&json!({"targets": [{"cidr": "10.20.30.0/24", "ports": [22]}]}))
                .unwrap();
        build(
            ROOT,
            &scope,
            &["169.254.0.0/16".parse().unwrap()],
            &["0.0.0.0/0".parse().unwrap()],
            dns,
        )
        .unwrap()
    }

    fn host_only(dns: bool) -> PolicySet {
        let scope = TargetScope::parse(&json!({"targets": [{"host": "example.com"}]})).unwrap();
        build(
            ROOT,
            &scope,
            &["169.254.0.0/16".parse().unwrap()],
            &["0.0.0.0/0".parse().unwrap()],
            dns,
        )
        .unwrap()
    }

    fn np_json(name: &str, hash: &str, managed: bool, kind: &str) -> String {
        np_json_for(name, hash, managed, kind, ROOT)
    }

    /// Like `np_json`, with the task-scope label naming `label_root` (which may differ from the root in the name).
    fn np_json_for(name: &str, hash: &str, managed: bool, kind: &str, label_root: Uuid) -> String {
        let mut labels = json!({LABEL_SCOPE: label_root.to_string(), LABEL_SCOPE_POLICY: kind});
        if managed {
            labels[LABEL_MANAGED_BY] = json!("kubeclaw");
        }
        json!({
            "apiVersion": "networking.k8s.io/v1", "kind": "NetworkPolicy",
            "metadata": {"name": name, "uid": "u-1", "labels": labels, "annotations": {ANNOTATION_HASH: hash}},
            "spec": {"podSelector": {}}
        })
        .to_string()
    }

    fn ok_created(body: &[u8]) -> (u16, String) {
        (201, String::from_utf8_lossy(body).into_owned())
    }

    fn ops_of(seen: &super::super::background::background_tests::Seen) -> Vec<(String, String)> {
        seen.lock()
            .unwrap()
            .iter()
            .map(|(m, p, _)| {
                (
                    m.clone(),
                    path_of(p).rsplit('/').next().unwrap().to_string(),
                )
            })
            .collect()
    }

    fn count(op: &str, outcome: &str) -> u64 {
        OPS.with(&[op, outcome]).get()
    }

    #[tokio::test]
    async fn ensure_creates_each_policy_and_201_is_done() {
        let _g = serial().await;
        let (client, seen) = route_client(|m, p, b| match (m, path_of(p)) {
            ("POST", p) if p.ends_with("/networkpolicies") => ok_created(b),
            _ => (500, status_json(500)),
        });
        let r = runner(client);
        let s = set(true);
        r.ensure_policies_at(ROOT, &s, Instant::now())
            .await
            .unwrap();
        let (main, dns) = policy_names(ROOT);
        let posted: Vec<String> = seen
            .lock()
            .unwrap()
            .iter()
            .map(|(_, _, b)| {
                serde_json::from_slice::<Value>(b).unwrap()["metadata"]["name"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect();
        assert_eq!(posted, [main, dns]);
        assert_eq!(ops_of(&seen).iter().filter(|(m, _)| m == "POST").count(), 2);
    }

    #[tokio::test]
    async fn a_409_with_an_equal_hash_is_done_and_creates_nothing_more() {
        let _g = serial().await;
        let s = set(false);
        let (name, _) = policy_names(ROOT);
        let existing = np_json(&name, &s.hash, true, "egress");
        let (client, seen) = route_client(move |m, p, _| match (m, path_of(p)) {
            ("POST", _) => (409, status_json(409)),
            ("GET", p) if p.ends_with(&name) => (200, existing.clone()),
            _ => (500, status_json(500)),
        });
        runner(client)
            .ensure_policies_at(ROOT, &s, Instant::now())
            .await
            .unwrap();
        let methods: Vec<String> = seen
            .lock()
            .unwrap()
            .iter()
            .map(|(m, ..)| m.clone())
            .collect();
        assert_eq!(methods, ["POST", "GET"]);
    }

    #[tokio::test]
    async fn a_409_with_a_different_hash_deletes_then_creates() {
        let _g = serial().await;
        let s = set(false);
        let (name, _) = policy_names(ROOT);
        let existing = np_json(&name, "stale", true, "egress");
        let first = Arc::new(StdMutex::new(true));
        let (client, seen) = route_client(move |m, p, b| match (m, path_of(p)) {
            ("POST", _) if std::mem::replace(&mut *first.lock().unwrap(), false) => {
                (409, status_json(409))
            }
            ("POST", _) => ok_created(b),
            ("GET", p) if p.ends_with(&name) => (200, existing.clone()),
            ("DELETE", p) if p.ends_with(&name) => (200, status_json(200)),
            _ => (500, status_json(500)),
        });
        runner(client)
            .ensure_policies_at(ROOT, &s, Instant::now())
            .await
            .unwrap();
        let methods: Vec<String> = seen
            .lock()
            .unwrap()
            .iter()
            .map(|(m, ..)| m.clone())
            .collect();
        assert_eq!(methods, ["POST", "GET", "DELETE", "POST"]);
        // The delete is pinned to the object that was compared.
        let del = seen
            .lock()
            .unwrap()
            .iter()
            .find(|(m, ..)| m == "DELETE")
            .unwrap()
            .2
            .clone();
        assert_eq!(
            serde_json::from_slice::<Value>(&del).unwrap()["preconditions"]["uid"],
            "u-1"
        );
    }

    #[tokio::test]
    async fn a_delete_answering_409_means_changed_under_us_and_converges() {
        let _g = serial().await;
        let s = set(false);
        let (name, _) = policy_names(ROOT);
        let stale = np_json(&name, "stale", true, "egress");
        let current = np_json(&name, &s.hash, true, "egress");
        let gets = Arc::new(StdMutex::new(0));
        let (client, seen) = route_client(move |m, p, _| match (m, path_of(p)) {
            ("POST", _) => (409, status_json(409)),
            ("GET", p) if p.ends_with(&name) => {
                let mut n = gets.lock().unwrap();
                *n += 1;
                (
                    200,
                    if *n == 1 {
                        stale.clone()
                    } else {
                        current.clone()
                    },
                )
            }
            ("DELETE", _) => (409, status_json(409)),
            _ => (500, status_json(500)),
        });
        runner(client)
            .ensure_policies_at(ROOT, &s, Instant::now())
            .await
            .unwrap();
        let methods: Vec<String> = seen
            .lock()
            .unwrap()
            .iter()
            .map(|(m, ..)| m.clone())
            .collect();
        assert_eq!(methods, ["POST", "GET", "DELETE", "POST", "GET"]);
    }

    #[tokio::test]
    async fn a_foreign_object_with_a_matching_hash_is_refused_not_exists() {
        let _g = serial().await;
        let s = set(false);
        let (name, _) = policy_names(ROOT);
        let foreign = np_json(&name, &s.hash, false, "egress");
        let (client, seen) = route_client(move |m, p, _| match (m, path_of(p)) {
            ("POST", _) => (409, status_json(409)),
            ("GET", p) if p.ends_with(&name) => (200, foreign.clone()),
            _ => (500, status_json(500)),
        });
        let r = runner(client);
        assert!(r
            .ensure_policies_at(ROOT, &s, Instant::now())
            .await
            .is_err());
        assert!(!seen.lock().unwrap().iter().any(|(m, ..)| m == "DELETE"));
        // Not cached as ensured.
        assert!(r
            .ensure_policies_at(ROOT, &s, Instant::now())
            .await
            .is_err());
    }

    #[tokio::test]
    async fn a_stale_policy_not_managed_by_kubeclaw_is_never_replaced() {
        let _g = serial().await;
        let s = set(false);
        let (name, _) = policy_names(ROOT);
        let foreign = np_json(&name, "stale", false, "egress");
        let (client, seen) = route_client(move |m, p, _| match (m, path_of(p)) {
            ("POST", _) => (409, status_json(409)),
            ("GET", p) if p.ends_with(&name) => (200, foreign.clone()),
            _ => (500, status_json(500)),
        });
        let r = runner(client);
        assert!(r
            .ensure_policies_at(ROOT, &s, Instant::now())
            .await
            .is_err());
        assert!(!seen.lock().unwrap().iter().any(|(m, ..)| m == "DELETE"));
    }

    /// Managed-by is present but the task-scope label names another root than the name: not ours either (the replace path).
    #[tokio::test]
    async fn a_managed_policy_labelled_for_another_root_is_never_replaced() {
        let _g = serial().await;
        let s = set(false);
        let (name, _) = policy_names(ROOT);
        let other = np_json_for(&name, "stale", true, "egress", Uuid::from_u128(0x78));
        let (client, seen) = route_client(move |m, p, _| match (m, path_of(p)) {
            ("POST", _) => (409, status_json(409)),
            ("GET", p) if p.ends_with(&name) => (200, other.clone()),
            _ => (500, status_json(500)),
        });
        let r = runner(client);
        assert!(r
            .ensure_policies_at(ROOT, &s, Instant::now())
            .await
            .is_err());
        assert!(!seen.lock().unwrap().iter().any(|(m, ..)| m == "DELETE"));
    }

    #[tokio::test]
    async fn a_403_on_create_is_policy_forbidden_and_never_cached() {
        let _g = serial().await;
        let allow = Arc::new(StdMutex::new(false));
        let a = allow.clone();
        let (client, seen) = route_client(move |m, p, b| match (m, path_of(p)) {
            ("POST", _) if !*a.lock().unwrap() => (403, status_json(403)),
            ("POST", _) => ok_created(b),
            _ => (500, status_json(500)),
        });
        let r = runner(client);
        let s = set(false);
        let now = Instant::now();
        let e = r.ensure_policies_at(ROOT, &s, now).await.unwrap_err();
        assert!(policy_forbidden(&e), "{e:#}");
        assert!(!policy_forbidden(&anyhow::anyhow!("plain")));
        // The failure is no denial and no success: the next call asks the API server again, and succeeds once RBAC allows it.
        let e = r.ensure_policies_at(ROOT, &s, now).await.unwrap_err();
        assert!(policy_forbidden(&e));
        *allow.lock().unwrap() = true;
        r.ensure_policies_at(ROOT, &s, now).await.unwrap();
        assert_eq!(seen.lock().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn another_failure_is_an_error_and_clears_the_roots_cache() {
        let _g = serial().await;
        let fail = Arc::new(StdMutex::new(false));
        let f = fail.clone();
        let (client, seen) = route_client(move |m, p, b| match (m, path_of(p)) {
            ("POST", _) if *f.lock().unwrap() => (500, status_json(500)),
            ("POST", _) => ok_created(b),
            _ => (500, status_json(500)),
        });
        let r = runner(client);
        let s = set(false);
        let t0 = Instant::now();
        r.ensure_policies_at(ROOT, &s, t0).await.unwrap();
        // A cached answer is served without a call, even when the API is down now.
        *fail.lock().unwrap() = true;
        r.ensure_policies_at(ROOT, &s, t0 + Duration::from_secs(10))
            .await
            .unwrap();
        assert_eq!(seen.lock().unwrap().len(), 1);
        // After expiry it asks, fails, and the failure clears the root's entries.
        let e = r
            .ensure_policies_at(ROOT, &s, t0 + Duration::from_secs(61))
            .await
            .unwrap_err();
        assert!(!policy_forbidden(&e));
        *fail.lock().unwrap() = false;
        r.ensure_policies_at(ROOT, &s, t0 + Duration::from_secs(62))
            .await
            .unwrap();
        assert_eq!(seen.lock().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn a_second_ensure_within_60_s_makes_no_api_call() {
        let _g = serial().await;
        let (client, seen) = route_client(|m, p, b| match (m, path_of(p)) {
            ("POST", _) => ok_created(b),
            _ => (500, status_json(500)),
        });
        let r = runner(client);
        let s = set(false);
        let t0 = Instant::now();
        r.ensure_policies_at(ROOT, &s, t0).await.unwrap();
        r.ensure_policies_at(ROOT, &s, t0 + Duration::from_secs(59))
            .await
            .unwrap();
        assert_eq!(seen.lock().unwrap().len(), 1);
        r.ensure_policies_at(ROOT, &s, t0 + Duration::from_secs(60))
            .await
            .unwrap();
        assert_eq!(
            seen.lock().unwrap().len(),
            2,
            "the cache expires after 60 s"
        );
    }

    #[tokio::test]
    async fn a_changed_hash_is_not_served_from_the_cache() {
        let _g = serial().await;
        let (client, seen) = route_client(|m, p, b| match (m, path_of(p)) {
            ("POST", _) => ok_created(b),
            _ => (500, status_json(500)),
        });
        let r = runner(client);
        let t0 = Instant::now();
        let a = set(false);
        let other = TargetScope::parse(&json!({"targets": [{"cidr": "10.20.31.0/24"}]})).unwrap();
        let b = build(
            ROOT,
            &other,
            &["169.254.0.0/16".parse().unwrap()],
            &["0.0.0.0/0".parse().unwrap()],
            false,
        )
        .unwrap();
        assert_ne!(a.hash, b.hash);
        r.ensure_policies_at(ROOT, &a, t0).await.unwrap();
        r.ensure_policies_at(ROOT, &b, t0 + Duration::from_secs(1))
            .await
            .unwrap();
        assert_eq!(seen.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn a_later_dns_pod_of_the_same_root_creates_the_dns_policy_despite_a_cached_ensure() {
        let _g = serial().await;
        let (client, seen) = route_client(|m, p, b| match (m, path_of(p)) {
            ("POST", _) => ok_created(b),
            _ => (500, status_json(500)),
        });
        let r = runner(client);
        let t0 = Instant::now();
        let plain = set(false);
        let with_dns = set(true);
        assert_eq!(
            plain.hash, with_dns.hash,
            "the hash does not cover the dns flag"
        );
        r.ensure_policies_at(ROOT, &plain, t0).await.unwrap();
        let (_, dns_name) = policy_names(ROOT);
        assert!(!seen
            .lock()
            .unwrap()
            .iter()
            .any(|(_, _, b)| String::from_utf8_lossy(b).contains(&dns_name)));
        r.ensure_policies_at(ROOT, &with_dns, t0 + Duration::from_secs(1))
            .await
            .unwrap();
        let posted_dns = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, _, b)| {
                m == "POST"
                    && String::from_utf8_lossy(b).contains(&format!("\"name\":\"{dns_name}\""))
            })
            .count();
        assert_eq!(posted_dns, 1);
        // And now both are cached.
        let n = seen.lock().unwrap().len();
        r.ensure_policies_at(ROOT, &with_dns, t0 + Duration::from_secs(2))
            .await
            .unwrap();
        r.ensure_policies_at(ROOT, &plain, t0 + Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(seen.lock().unwrap().len(), n);
    }

    #[tokio::test]
    async fn a_host_only_set_with_no_dns_makes_no_call() {
        let _g = serial().await;
        let (client, seen) = route_client(|_, _, _| (500, status_json(500)));
        let s = host_only(false);
        assert!(s.egress.is_none() && s.dns.is_none());
        runner(client)
            .ensure_policies_at(ROOT, &s, Instant::now())
            .await
            .unwrap();
        assert!(seen.lock().unwrap().is_empty());
        // With cluster DNS the dns policy alone is created.
        let (client, seen) = route_client(|m, p, b| match (m, path_of(p)) {
            ("POST", _) => ok_created(b),
            _ => (500, status_json(500)),
        });
        runner(client)
            .ensure_policies_at(ROOT, &host_only(true), Instant::now())
            .await
            .unwrap();
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn delete_refuses_a_name_outside_kc_task_and_leaves_an_unmanaged_object_alone() {
        let _g = serial().await;
        let (client, seen) = route_client(|m, p, _| match (m, path_of(p)) {
            ("GET", p) if p.ends_with(&format!("kc-task-{ROOT}")) => (
                200,
                np_json(&format!("kc-task-{ROOT}"), "h", false, "egress"),
            ),
            _ => (500, status_json(500)),
        });
        let r = runner(client);
        for bad in [
            "kubeclaw-sandbox-deny",
            "kc-task-x",
            "kc-task-",
            "kc-task-00000000-0000-0000-0000-000000000077-dnsx",
        ] {
            assert!(r.delete_policy(bad).await.is_err(), "{bad}");
        }
        assert!(
            seen.lock().unwrap().is_empty(),
            "a refused name sends no request"
        );
        // Right name, no managed-by label: read, never deleted.
        r.delete_policy(&format!("kc-task-{ROOT}")).await.unwrap();
        let methods: Vec<String> = seen
            .lock()
            .unwrap()
            .iter()
            .map(|(m, ..)| m.clone())
            .collect();
        assert_eq!(methods, ["GET"]);
    }

    /// Managed-by is present but the task-scope label names another root than the name: read, never deleted.
    #[tokio::test]
    async fn delete_leaves_a_managed_object_labelled_for_another_root_alone() {
        let _g = serial().await;
        let (main, _) = policy_names(ROOT);
        let body = np_json_for(&main, "h", true, "egress", Uuid::from_u128(0x78));
        let (client, seen) = route_client(move |m, _, _| match m {
            "GET" => (200, body.clone()),
            _ => (500, status_json(500)),
        });
        let r = runner(client);
        r.delete_policy(&main).await.unwrap();
        let methods: Vec<String> = seen
            .lock()
            .unwrap()
            .iter()
            .map(|(m, ..)| m.clone())
            .collect();
        assert_eq!(methods, ["GET"]);
    }

    #[tokio::test]
    async fn delete_removes_a_managed_policy_treats_404_as_done_and_clears_the_cache() {
        let _g = serial().await;
        let (main, _) = policy_names(ROOT);
        let m2 = main.clone();
        let gone = Arc::new(StdMutex::new(false));
        let g2 = gone.clone();
        let (client, seen) = route_client(move |m, p, b| match (m, path_of(p)) {
            ("POST", _) => ok_created(b),
            ("GET", p) if p.ends_with(&m2) && !*g2.lock().unwrap() => {
                (200, np_json(&m2, "h", true, "egress"))
            }
            ("GET", _) => (404, status_json(404)),
            ("DELETE", p) if p.ends_with(&m2) => (200, status_json(200)),
            _ => (500, status_json(500)),
        });
        let r = runner(client);
        let s = set(false);
        let t0 = Instant::now();
        r.ensure_policies_at(ROOT, &s, t0).await.unwrap();
        r.delete_policy(&main).await.unwrap();
        assert!(seen.lock().unwrap().iter().any(|(m, ..)| m == "DELETE"));
        // The sweep deleted it: an ensure inside the 60 s window must recreate, not trust the cache.
        let before = seen.lock().unwrap().len();
        r.ensure_policies_at(ROOT, &s, t0 + Duration::from_secs(5))
            .await
            .unwrap();
        assert!(seen.lock().unwrap().len() > before);
        *gone.lock().unwrap() = true;
        r.delete_policy(&main).await.unwrap();
    }

    #[tokio::test]
    async fn list_selects_managed_by_and_task_scope_and_parses_roots_kinds_and_hashes() {
        let _g = serial().await;
        let (main, dns) = policy_names(ROOT);
        let (m2, d2) = (main.clone(), dns.clone());
        let (client, seen) = route_client(move |m, p, _| {
            match (m, path_of(p)) {
            ("GET", p) if p.ends_with("/networkpolicies") => (
                200,
                json!({"apiVersion": "networking.k8s.io/v1", "kind": "NetworkPolicyList", "metadata": {}, "items": [
                    serde_json::from_str::<Value>(&np_json(&m2, "h1", true, "egress")).unwrap(),
                    serde_json::from_str::<Value>(&np_json(&d2, "h1", true, "dns")).unwrap(),
                    {"metadata": {"name": "kc-task-odd", "labels": {LABEL_SCOPE: "not-a-uuid", LABEL_MANAGED_BY: "kubeclaw"}}, "spec": {"podSelector": {}}},
                ]})
                .to_string(),
            ),
            _ => (500, status_json(500)),
        }
        });
        let got = runner(client).list_policies().await.unwrap();
        let q = seen.lock().unwrap()[0].1.clone();
        assert!(q.contains("labelSelector=app.kubernetes.io%2Fmanaged-by%3Dkubeclaw%2Ckubeclaw.io%2Ftask-scope"), "{q}");
        assert_eq!(
            got,
            vec![
                TaskPolicy {
                    name: main,
                    root: Some(ROOT),
                    kind: TaskPolicyKind::Egress,
                    hash: Some("h1".into())
                },
                TaskPolicy {
                    name: dns,
                    root: Some(ROOT),
                    kind: TaskPolicyKind::Dns,
                    hash: Some("h1".into())
                },
                TaskPolicy {
                    name: "kc-task-odd".into(),
                    root: None,
                    kind: TaskPolicyKind::Unknown,
                    hash: None
                },
            ]
        );
    }

    #[tokio::test]
    async fn a_failed_list_is_an_error() {
        let _g = serial().await;
        let (client, _s) = route_client(|_, _, _| (403, status_json(403)));
        let e = runner(client).list_policies().await.unwrap_err();
        assert!(policy_forbidden(&e));
    }

    #[tokio::test]
    async fn ops_counter_records_create_exists_error() {
        let _g = serial().await;
        let before = |o: &str, r: &str| count(o, r);
        let (c0, e0, x0, l0) = (
            before("create", "ok"),
            before("create", "exists"),
            before("create", "error"),
            before("list", "ok"),
        );
        // ok
        let (client, _s) = route_client(|m, p, b| match (m, path_of(p)) {
            ("POST", _) => ok_created(b),
            _ => (500, status_json(500)),
        });
        runner(client)
            .ensure_policies_at(ROOT, &set(false), Instant::now())
            .await
            .unwrap();
        // exists
        let s = set(false);
        let name = policy_names(ROOT).0;
        let existing = np_json(&name, &s.hash, true, "egress");
        let (client, _s) = route_client(move |m, _, _| match m {
            "POST" => (409, status_json(409)),
            _ => (200, existing.clone()),
        });
        runner(client)
            .ensure_policies_at(ROOT, &s, Instant::now())
            .await
            .unwrap();
        // error
        let (client, _s) = route_client(|_, _, _| (500, status_json(500)));
        runner(client)
            .ensure_policies_at(ROOT, &s, Instant::now())
            .await
            .unwrap_err();
        // list
        let (client, _s) = route_client(|_, _, _| {
            (200, json!({"apiVersion": "networking.k8s.io/v1", "kind": "NetworkPolicyList", "metadata": {}, "items": []}).to_string())
        });
        runner(client).list_policies().await.unwrap();
        assert_eq!(count("create", "ok") - c0, 1);
        assert_eq!(count("create", "exists") - e0, 1);
        assert_eq!(count("create", "error") - x0, 1);
        assert_eq!(count("list", "ok") - l0, 1);
        let mut out = String::new();
        render(&mut out);
        assert!(
            out.contains("kubeclaw_task_network_policy_ops_total{op=\"replace\",outcome=\"ok\"} "),
            "{out}"
        );
        assert!(out.contains("# TYPE kubeclaw_task_network_policies_active gauge"));
    }

    #[tokio::test]
    async fn the_trait_methods_reach_the_runner_and_the_disabled_runner_refuses() {
        use crate::jobs::{DisabledJobRunner, JobRunner};
        let _g = serial().await;
        let d = DisabledJobRunner;
        assert!(d.task_policy_ensure(ROOT, &set(false)).await.is_err());
        assert!(d.task_policies().await.is_err());
        assert!(d.task_policy_delete(&policy_names(ROOT).0).await.is_err());
        let (client, seen) = route_client(|m, p, b| match (m, path_of(p)) {
            ("POST", _) => ok_created(b),
            _ => (500, status_json(500)),
        });
        runner(client)
            .task_policy_ensure(ROOT, &set(false))
            .await
            .unwrap();
        assert_eq!(seen.lock().unwrap().len(), 1);
    }
}
