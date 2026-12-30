//! Cached `SelfSubjectAccessReview` probes (pods/exec, persistentvolumeclaims, networkpolicies) with background re-probing.

use super::*;

/// The cached `create <resource>` access answer (pods/exec for warm sandboxes, persistentvolumeclaims for volumes). Only a definitive answer from the review's status is kept
/// (allowed or denied); a timeout or API error leaves it unknown, and `warm_available` then re-probes in the
/// background at most every `WARM_REPROBE_EVERY`.
#[derive(Default)]
pub(super) struct AccessProbe {
    /// 0 = unknown, 1 = allowed, 2 = denied.
    pub(super) state: std::sync::atomic::AtomicU8,
    last_attempt: std::sync::Mutex<Option<std::time::Instant>>,
}

const WARM_REPROBE_EVERY: Duration = Duration::from_secs(30);

/// What an access probe asks about: `create <resource>[/<subresource>]` in the API group `group` ("" is the core group). The
/// review must name the group the Role grants the resource in, or the API server answers for another resource.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct AccessTarget {
    pub(super) group: &'static str,
    pub(super) resource: &'static str,
    pub(super) subresource: Option<&'static str>,
}

/// `create pods/exec` (core group), for warm sandboxes.
pub(super) const PODS_EXEC: AccessTarget = AccessTarget { group: "", resource: "pods", subresource: Some("exec") };
/// `create persistentvolumeclaims` (core group), for managed volumes.
pub(super) const PERSISTENT_VOLUME_CLAIMS: AccessTarget = AccessTarget { group: "", resource: "persistentvolumeclaims", subresource: None };
/// `create networkpolicies.networking.k8s.io`, for per-task network policies.
pub(super) const NETWORK_POLICIES: AccessTarget = AccessTarget { group: "networking.k8s.io", resource: "networkpolicies", subresource: None };

/// One `SelfSubjectAccessReview` for `create pods/exec` in `namespace`: `Some(answer)` only when the API server answered.
pub(super) async fn probe_exec_access(client: kube::Client, namespace: &str) -> Option<bool> {
    probe_access(client, namespace, PODS_EXEC).await
}

/// The `SelfSubjectAccessReview` asking whether the caller may `create` `target` in `namespace`.
fn access_review(namespace: &str, target: AccessTarget) -> k8s_openapi::api::authorization::v1::SelfSubjectAccessReview {
    use k8s_openapi::api::authorization::v1::{ResourceAttributes, SelfSubjectAccessReview, SelfSubjectAccessReviewSpec};
    SelfSubjectAccessReview {
        spec: SelfSubjectAccessReviewSpec {
            resource_attributes: Some(ResourceAttributes {
                namespace: Some(namespace.to_string()),
                verb: Some("create".into()),
                group: Some(target.group.to_string()),
                resource: Some(target.resource.into()),
                subresource: target.subresource.map(str::to_string),
                ..Default::default()
            }),
            ..Default::default()
        },
        ..Default::default()
    }
}

/// One `SelfSubjectAccessReview` for `create` `target` (its API group, resource and subresource) in `namespace`.
pub(super) async fn probe_access(client: kube::Client, namespace: &str, target: AccessTarget) -> Option<bool> {
    use k8s_openapi::api::authorization::v1::SelfSubjectAccessReview;
    let review = access_review(namespace, target);
    let resource = target.resource;
    let api: Api<SelfSubjectAccessReview> = Api::all(client);
    match timeout(SANDBOX_GET_TIMEOUT, api.create(&PostParams::default(), &review)).await {
        Ok(Ok(r)) => r.status.map(|s| s.allowed),
        Ok(Err(e)) => {
            tracing::warn!(error = %e, resource, "could not check whether the coordinator may create this resource; the feature is unavailable until a check succeeds");
            None
        }
        Err(_) => {
            tracing::warn!(resource, "timed out checking whether the coordinator may create this resource; the feature is unavailable until a check succeeds");
            None
        }
    }
}

impl AccessProbe {
    /// Stores a definitive answer (`what` names the feature in the log); `None` (a failed probe) changes nothing.
    pub(super) fn record(&self, answer: Option<bool>, namespace: &str, what: &str) {
        use std::sync::atomic::Ordering::SeqCst;
        *self.last_attempt.lock().unwrap() = Some(std::time::Instant::now());
        match answer {
            Some(true) => {
                tracing::info!(namespace, "the coordinator may create {what}; the feature is available");
                self.state.store(1, SeqCst);
            }
            Some(false) => {
                tracing::warn!(
                    namespace,
                    "the coordinator may not create {what} (the optional RBAC component is not installed?); the feature is unavailable and the answer is cached: restart the coordinator after installing the component"
                );
                self.state.store(2, SeqCst);
            }
            None => {}
        }
    }

    /// The cached answer; while unknown, re-probes in the background at most every `WARM_REPROBE_EVERY` and answers false.
    pub(super) fn available(self: &std::sync::Arc<Self>, client: &kube::Client, namespace: &str, target: AccessTarget) -> bool {
        use std::sync::atomic::Ordering::SeqCst;
        match self.state.load(SeqCst) {
            1 => true,
            2 => false,
            _ => {
                let due = {
                    let mut last = self.last_attempt.lock().unwrap();
                    let due = last.is_none_or(|t| t.elapsed() >= WARM_REPROBE_EVERY);
                    if due {
                        *last = Some(std::time::Instant::now());
                    }
                    due
                };
                if due {
                    if let Ok(h) = tokio::runtime::Handle::try_current() {
                        let (probe, client, ns) = (self.clone(), client.clone(), namespace.to_string());
                        h.spawn(async move {
                            let answer = probe_access(client, &ns, target).await;
                            probe.record(answer, &ns, &access_name(target));
                        });
                    }
                }
                false
            }
        }
    }
}

fn access_name(target: AccessTarget) -> String {
    target.subresource.map_or_else(|| target.resource.to_string(), |s| format!("{}/{s}", target.resource))
}

/// The base NetworkPolicy that denies all traffic of `kubeclaw.io/sandbox: "none"` pods.
pub(crate) const SANDBOX_DENY_POLICY: &str = "kubeclaw-sandbox-deny";
/// How long a positive or negative readiness answer is reused.
pub(crate) const SANDBOX_READY_TTL: Duration = Duration::from_secs(30);
/// A negative answer (missing policy or a failed check) is reused only this long, so recovery is noticed quickly.
pub(crate) const SANDBOX_NOT_READY_TTL: Duration = Duration::from_secs(5);
/// The API `get` is abandoned (and counted as an error) after this long.
pub(crate) const SANDBOX_GET_TIMEOUT: Duration = Duration::from_secs(5);

/// A time-boxed cache of one boolean check (positives 30 s, negatives 5 s). The clock and the check are parameters so the
/// behaviour is unit-testable. A check error counts as "not ready", is cached like any negative answer and is never propagated.
/// A missing policy and a failed check are both logged at ERROR, so at most once per negative TTL.
#[derive(Default)]
pub(crate) struct ReadyCache {
    state: tokio::sync::Mutex<Option<(std::time::Instant, super::NetworkState)>>,
}

impl ReadyCache {
    /// `now` decides whether a stored answer is still fresh; `clock` is read AFTER the check completes and stamps the new
    /// entry, so a slow (e.g. timed-out) check does not produce an entry that is already partly expired.
    #[cfg(test)]
    pub(crate) async fn get<F, Fut, C>(&self, now: std::time::Instant, clock: C, check: F) -> bool
    where
        C: FnOnce() -> std::time::Instant,
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<bool, String>>,
    {
        self.get_state(now, clock, check).await == super::NetworkState::Ready
    }

    /// Like `get`, but tells a definitive "policy missing" (`Ok(false)`) from a failed check (`Err`, `Unknown`).
    pub(crate) async fn get_state<F, Fut, C>(&self, now: std::time::Instant, clock: C, check: F) -> super::NetworkState
    where
        C: FnOnce() -> std::time::Instant,
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<bool, String>>,
    {
        use super::NetworkState;
        // Held across the check: concurrent callers wait for one `get` instead of each issuing their own.
        let mut st = self.state.lock().await;
        if let Some((at, v)) = *st {
            let ttl = if v == NetworkState::Ready { SANDBOX_READY_TTL } else { SANDBOX_NOT_READY_TTL };
            if now.saturating_duration_since(at) < ttl {
                return v;
            }
        }
        let v = match check().await {
            Ok(true) => NetworkState::Ready,
            Ok(false) => {
                tracing::error!(policy = SANDBOX_DENY_POLICY, "the sandbox network policy is missing; network: none sandboxes are refused");
                NetworkState::Missing
            }
            Err(e) => {
                tracing::error!(error = %e, policy = SANDBOX_DENY_POLICY, "could not check the sandbox network policy; network: none sandboxes are refused");
                NetworkState::Unknown
            }
        };
        *st = Some((clock(), v));
        v
    }
}

/// `get`, with a 404 (by status code, whatever the Status `reason`) as `None`.
pub(super) async fn get_or_none<K>(api: &Api<K>, name: &str) -> Result<Option<K>, kube::Error>
where
    K: Clone + serde::de::DeserializeOwned + std::fmt::Debug,
{
    match api.get(name).await {
        Ok(o) => Ok(Some(o)),
        Err(kube::Error::Api(e)) if e.code == 404 => Ok(None),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn attrs(target: AccessTarget) -> k8s_openapi::api::authorization::v1::ResourceAttributes {
        access_review("kubeclaw", target).spec.resource_attributes.expect("resource attributes")
    }

    /// The review names the API group the RBAC components grant each resource in: networkpolicies live in
    /// networking.k8s.io, and a review without that group asks about a core-group resource the Role never grants.
    #[test]
    fn each_probe_asks_about_create_in_the_resource_s_own_api_group() {
        let cases = [
            (NETWORK_POLICIES, "networking.k8s.io", "networkpolicies", None),
            (PODS_EXEC, "", "pods", Some("exec")),
            (PERSISTENT_VOLUME_CLAIMS, "", "persistentvolumeclaims", None),
        ];
        for (target, group, resource, subresource) in cases {
            let a = attrs(target);
            assert_eq!(a.group.as_deref(), Some(group), "{target:?}");
            assert_eq!(a.resource.as_deref(), Some(resource), "{target:?}");
            assert_eq!(a.subresource.as_deref(), subresource, "{target:?}");
            assert_eq!(a.verb.as_deref(), Some("create"), "{target:?}");
            assert_eq!(a.namespace.as_deref(), Some("kubeclaw"), "{target:?}");
        }
        assert_eq!(access_name(PODS_EXEC), "pods/exec");
        assert_eq!(access_name(NETWORK_POLICIES), "networkpolicies");
    }

    /// The startup probe behind KUBECLAW_TASK_NETWORK_POLICIES sends the networking.k8s.io group: without it the API server
    /// answers for a core-group "networkpolicies" that no Role grants, and the coordinator warned that an installed Role was missing.
    #[tokio::test]
    async fn the_task_policy_probe_asks_about_networkpolicies_in_networking_k8s_io() {
        use crate::jobs::k8s::background::background_tests::{path_of, route_client, runner};
        let (client, seen) = route_client(|method, path, _| match (method, path_of(path)) {
            ("POST", p) if p.ends_with("/selfsubjectaccessreviews") => (
                201,
                serde_json::json!({"apiVersion": "authorization.k8s.io/v1", "kind": "SelfSubjectAccessReview", "metadata": {}, "spec": {}, "status": {"allowed": true}}).to_string(),
            ),
            _ => (500, String::new()),
        });
        assert_eq!(runner(client).probe_task_policies().await, Some(true));
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        let body: serde_json::Value = serde_json::from_slice(&seen[0].2).unwrap();
        assert_eq!(
            body["spec"]["resourceAttributes"],
            serde_json::json!({"namespace": "kubeclaw", "verb": "create", "group": "networking.k8s.io", "resource": "networkpolicies"})
        );
    }
}
