//! Records a token-bearing Job's pod address (and pod uid) in the Job registry before the Job is fed anything.
//!
//! The broker binds a Job's token to the pod it was issued for by comparing the peer address of each request with the
//! address written here, so the write has to exist before the container can act on what it is given. Both stdin writes
//! (the workspace init container's and the tool's) wait for it, which is stricter than "before the invocation".
//!
//! How early: a pod cannot have an address before its token Secret is mounted (the kubelet mounts volumes before it
//! creates the pod sandbox), and the Secret is created right after the Job, so polling starts at the first moment an
//! address can exist. The address is then recorded within one poll interval of the sandbox being reported. A container
//! can send its first request only after the sandbox, any init containers and its own start, so a background Job that
//! calls the broker without waiting for a feed can still race this write by a few hundred milliseconds; the broker side
//! re-fetches for a bounded time and answers a retryable 503 until the address is there.

use super::*;
use std::net::IpAddr;
use uuid::Uuid;

/// How often the Job's pods are listed while waiting for an address.
pub(super) const POD_RECORD_POLL: Duration = Duration::from_millis(250);

/// The Job registry as the runner sees it.
#[async_trait]
pub trait JobRegistry: Send + Sync {
    /// Records the pod address once. False when the Job already ended, the row is unknown or an address is already set.
    async fn record_pod(&self, job: Uuid, ip: IpAddr, uid: &str) -> anyhow::Result<bool>;
    /// Marks the Job ended (write once).
    async fn end(&self, job: Uuid) -> anyhow::Result<()>;
}

/// The Postgres-backed registry.
pub struct PgJobRegistry(pub sqlx::PgPool);

#[async_trait]
impl JobRegistry for PgJobRegistry {
    async fn record_pod(&self, job: Uuid, ip: IpAddr, uid: &str) -> anyhow::Result<bool> {
        kubeclaw_store::egress::record_pod(&self.0, job, ip, uid).await
    }

    async fn end(&self, job: Uuid) -> anyhow::Result<()> {
        kubeclaw_store::egress::end_jobs(&self.0, &[job])
            .await
            .map(|_| ())
    }
}

/// The pods of `job_name` that the Job with `job_uid` controls. A pod that only carries the `job-name` label (anything
/// that can create pods in the namespace can add it) is skipped with a warning, so the pod that is recorded, fed and
/// observed is always the one the Job created.
pub(super) fn owned_pods(pods: Vec<Pod>, job_name: &str, job_uid: &str) -> Vec<Pod> {
    pods.into_iter()
        .filter(|pod| {
            let owned = pod.metadata.owner_references.iter().flatten().any(|o| {
                o.controller == Some(true) && o.kind == "Job" && o.uid == job_uid
            });
            if !owned {
                tracing::warn!(job = %job_name, pod = ?pod.metadata.name, "ignoring a pod labelled for the job that the job does not control");
            }
            owned
        })
        .collect()
}

/// The address and uid of a pod once both are reported; `Err` for an address that is not an IP.
fn addressed(pod: &Pod) -> anyhow::Result<Option<(IpAddr, String)>> {
    let ip = pod
        .status
        .as_ref()
        .and_then(|s| s.pod_ip.as_deref())
        .filter(|i| !i.is_empty());
    let uid = pod.metadata.uid.as_deref().filter(|u| !u.is_empty());
    match (ip, uid) {
        (Some(ip), Some(uid)) => Ok(Some((
            ip.parse().context("the pod address is not an IP")?,
            uid.to_string(),
        ))),
        _ => Ok(None),
    }
}

impl K8sJobRunner {
    /// A token-bearing Job needs the id its registration used and a registry to write to; with either missing nothing is
    /// minted or created. A `network: none` sandbox (`no_token`) has neither token nor registry row.
    pub(super) fn token_job_refusal(
        &self,
        no_token: bool,
        job_id: Option<Uuid>,
    ) -> Option<anyhow::Error> {
        if no_token {
            return None;
        }
        if job_id.is_none() {
            return Some(anyhow::anyhow!("a token-bearing job has no registered id"));
        }
        self.job_registry.is_none().then(|| {
            anyhow::anyhow!("a token-bearing job needs a job registry and the runner has none")
        })
    }

    /// Lists the Job's pods every `POD_RECORD_POLL` until one reports an address and a uid, then writes them once. The
    /// wait is bounded by the caller's own deadline (the foreground outer timeout, the background start deadline). A
    /// refused write (the Job ended or an address is already recorded) or any error fails the start.
    pub(super) async fn record_pod_address(
        &self,
        pods: &Api<Pod>,
        job_name: &str,
        job_uid: &str,
        job: Uuid,
    ) -> anyhow::Result<()> {
        let result = self.poll_and_record(pods, job_name, job_uid, job).await;
        if let Err(e) = &result {
            tracing::error!(job = %job_name, error = ?e, "the job's pod address could not be recorded; the job is not started");
        }
        result
    }

    async fn poll_and_record(
        &self,
        pods: &Api<Pod>,
        job_name: &str,
        job_uid: &str,
        job: Uuid,
    ) -> anyhow::Result<()> {
        let registry = self.job_registry.as_ref().context("no job registry")?;
        let params = ListParams::default().labels(&format!("job-name={job_name}"));
        loop {
            let list = pods.list(&params).await.context("listing the job's pods")?;
            for pod in &owned_pods(list.items, job_name, job_uid) {
                if let Some((ip, uid)) = addressed(pod)? {
                    // One write, for the first addressed pod: a Job never retries (backoff limit 0).
                    let written = registry
                        .record_pod(job, ip, &uid)
                        .await
                        .context("writing the pod address")?;
                    anyhow::ensure!(written, "the registry refused the pod address (the job ended or one is already recorded)");
                    return Ok(());
                }
            }
            sleep(POD_RECORD_POLL).await;
        }
    }
}

/// A recording registry for the runner's unit tests.
#[cfg(test)]
pub(super) mod fake {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    pub(in crate::jobs::k8s) struct FakeRegistry {
        pub records: Mutex<Vec<(Uuid, IpAddr, String)>>,
        pub ended: Mutex<Vec<Uuid>>,
        /// `Some(Ok(false))` or `Some(Err)` shapes the answer of `record_pod`.
        pub answer: Mutex<Option<Result<bool, String>>>,
        /// Called with each recorded write; lets a test timestamp it against the apiserver's request log.
        pub on_record: Mutex<Option<Box<dyn Fn() + Send>>>,
        /// The next `end` calls that fail, counted down.
        pub end_failures: Mutex<u32>,
        /// Called at each `end` call; lets a test order it against the apiserver's request log.
        pub on_end: Mutex<Option<Box<dyn Fn() + Send>>>,
        /// Every `end` call, failed or not.
        pub end_calls: Mutex<Vec<tokio::time::Instant>>,
    }

    impl FakeRegistry {
        pub fn arc() -> Arc<FakeRegistry> {
            Arc::default()
        }
    }

    #[async_trait]
    impl JobRegistry for FakeRegistry {
        async fn record_pod(&self, job: Uuid, ip: IpAddr, uid: &str) -> anyhow::Result<bool> {
            if let Some(f) = self.on_record.lock().unwrap().as_ref() {
                f();
            }
            self.records
                .lock()
                .unwrap()
                .push((job, ip, uid.to_string()));
            match self.answer.lock().unwrap().clone() {
                None | Some(Ok(true)) => Ok(true),
                Some(Ok(false)) => Ok(false),
                Some(Err(e)) => Err(anyhow::anyhow!(e)),
            }
        }

        async fn end(&self, job: Uuid) -> anyhow::Result<()> {
            if let Some(f) = self.on_end.lock().unwrap().as_ref() {
                f();
            }
            self.end_calls
                .lock()
                .unwrap()
                .push(tokio::time::Instant::now());
            {
                let mut left = self.end_failures.lock().unwrap();
                if *left > 0 {
                    *left -= 1;
                    anyhow::bail!("the registry is down");
                }
            }
            self.ended.lock().unwrap().push(job);
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::FakeRegistry;
    use super::*;
    use crate::jobs::k8s::background::background_tests::{
        global_log, inv, path_of, pod_json, pod_list, route_client, running, start_req,
        status_json, tool, Seen,
    };
    use crate::jobs::{JobResult, StartOutcome, WorkspaceAttachment};
    use kubeclaw_broker::KeyRing;
    use serde_json::{json, Value};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    fn runner(client: kube::Client, registry: Option<Arc<FakeRegistry>>) -> K8sJobRunner {
        let r = K8sJobRunner::new(
            client,
            "kubeclaw".into(),
            KeyRing::generate("k1"),
            Catalog::default(),
            "10.96.0.53".into(),
            "kubeclaw-coordinator:test".into(),
        );
        match registry {
            Some(reg) => r.with_job_registry(reg),
            None => r,
        }
    }

    fn pod_without_address() -> Value {
        json!({"metadata": {"name": "p0"}, "status": {"phase": "Pending"}})
    }

    fn owner(uid: &str) -> Value {
        json!({"apiVersion": "batch/v1", "kind": "Job", "name": "j", "uid": uid, "controller": true})
    }

    fn addressed_pod(name: &str, ip: &str) -> Value {
        json!({"metadata": {"name": name, "uid": format!("{name}-uid"), "ownerReferences": [owner("job-uid-1")]},
            "status": {"phase": "Pending", "podIP": ip}})
    }

    /// Job and Secret creates succeed; the pod list is `pods`; every attach fails.
    fn client_listing(
        pods: impl Fn() -> Vec<Value> + Send + Sync + 'static,
    ) -> (kube::Client, Seen) {
        route_client(move |method, path, body| match (method, path_of(path)) {
            ("POST", p) if p.ends_with("/jobs") => {
                let mut j: Value = serde_json::from_slice(body).unwrap();
                j["metadata"]["uid"] = json!("job-uid-1");
                (201, j.to_string())
            }
            ("POST", p) if p.ends_with("/secrets") => {
                (201, String::from_utf8_lossy(body).to_string())
            }
            ("GET", p) if p.ends_with("/pods") => (200, pod_list(pods())),
            ("DELETE", _) => (200, "{}".to_string()),
            _ => (500, status_json(500)),
        })
    }

    #[tokio::test(start_paused = true)]
    async fn the_pod_recorder_writes_once_and_polls_every_250_ms() {
        let lists = Arc::new(AtomicUsize::new(0));
        let seen_lists = lists.clone();
        let (client, _seen) = client_listing(move || {
            if seen_lists.fetch_add(1, Ordering::SeqCst) + 1 < 3 {
                vec![pod_without_address()]
            } else {
                // a second pod of the same Job is never recorded
                vec![
                    addressed_pod("p1", "10.1.2.3"),
                    addressed_pod("p2", "10.1.2.4"),
                ]
            }
        });
        let registry = FakeRegistry::arc();
        let r = runner(client.clone(), Some(registry.clone()));
        let pods: Api<Pod> = Api::namespaced(client, "kubeclaw");
        let job = uuid::Uuid::from_u128(0x5a5a);
        let started = tokio::time::Instant::now();
        r.record_pod_address(&pods, "job-x", "job-uid-1", job)
            .await
            .unwrap();
        assert_eq!(
            started.elapsed(),
            POD_RECORD_POLL * 2,
            "listed on the 1st, 2nd and 3rd poll"
        );
        assert_eq!(lists.load(Ordering::SeqCst), 3);
        let records = registry.records.lock().unwrap().clone();
        assert_eq!(
            records,
            vec![(job, "10.1.2.3".parse().unwrap(), "p1-uid".to_string())],
            "one write, for the first pod"
        );
        assert_eq!(POD_RECORD_POLL, Duration::from_millis(250));
    }

    #[tokio::test(start_paused = true)]
    async fn an_ipv6_pod_address_is_recorded_as_an_address() {
        let (client, _seen) = client_listing(|| vec![addressed_pod("p1", "fd00::1")]);
        let registry = FakeRegistry::arc();
        let pods: Api<Pod> = Api::namespaced(client.clone(), "kubeclaw");
        runner(client, Some(registry.clone()))
            .record_pod_address(&pods, "j", "job-uid-1", uuid::Uuid::nil())
            .await
            .unwrap();
        assert_eq!(
            registry.records.lock().unwrap()[0].1,
            "fd00::1".parse::<IpAddr>().unwrap()
        );
        // An address that is not an IP is an error, never an endless wait.
        let (client, _seen) = client_listing(|| vec![addressed_pod("p1", "not-an-ip")]);
        let pods: Api<Pod> = Api::namespaced(client.clone(), "kubeclaw");
        let err = runner(client, Some(FakeRegistry::arc()))
            .record_pod_address(&pods, "j", "job-uid-1", uuid::Uuid::nil())
            .await;
        assert!(err.is_err());
    }

    /// Index of the first request matching `f`.
    fn at(seen: &Seen, f: impl Fn(&str, &str) -> bool) -> Option<usize> {
        seen.lock()
            .unwrap()
            .iter()
            .position(|(m, p, _)| f(m, path_of(p)))
    }

    /// A registry whose every write appends a marker to the apiserver request log, so one list shows the order.
    fn marking_registry(seen: &Seen) -> Arc<FakeRegistry> {
        let registry = FakeRegistry::arc();
        let log = seen.clone();
        *registry.on_record.lock().unwrap() = Some(Box::new(move || {
            log.lock()
                .unwrap()
                .push(("REGISTRY".into(), "record_pod".into(), bytes::Bytes::new()));
        }));
        registry
    }

    fn attachment() -> WorkspaceAttachment {
        WorkspaceAttachment {
            sha256: "s".into(),
            mime: "text/plain".into(),
            bytes: b"x".to_vec(),
        }
    }

    /// Foreground and background: the pod list with an address and the registry write come before the first attach (the
    /// workspace init container's feed when there are attachments, the tool's otherwise).
    #[tokio::test]
    async fn the_invocation_is_not_fed_before_the_pod_address_is_recorded() {
        for (background, attachments) in
            [(false, false), (false, true), (true, false), (true, true)]
        {
            let (client, seen) = client_listing(|| {
                vec![{
                    // The workspace init container is running too, so an attachments feed can start.
                    let mut p = pod_json("Running", running());
                    p["status"]["initContainerStatuses"] = json!([{
                        "name": crate::jobs::WORKSPACE_INIT_CONTAINER_NAME, "ready": false, "restartCount": 0, "image": "i", "imageID": "",
                        "state": {"running": {"startedAt": "2026-10-07T00:00:00Z"}}
                    }]);
                    p
                }]
            });
            let registry = marking_registry(&seen);
            let r = runner(client, Some(registry.clone()));
            let atts = if attachments {
                vec![attachment()]
            } else {
                vec![]
            };
            if background {
                let mut req = start_req();
                req.attachments = atts;
                let out = r.start_background(&req).await.unwrap();
                assert!(
                    matches!(out, StartOutcome::Failed(_)),
                    "the attach fails in the mock: {out:?}"
                );
            } else {
                let mut t = tool();
                t.credentials = vec![];
                let _ = r
                    .attempt(
                        &t,
                        &inv(),
                        &PrincipalId(uuid::Uuid::new_v4()),
                        &atts,
                        None,
                        None,
                    )
                    .await
                    .unwrap();
            }
            let label = format!("background={background} attachments={attachments}");
            let secret = at(&seen, |m, p| m == "POST" && p.ends_with("/secrets")).expect(&label);
            let list = at(&seen, |m, p| m == "GET" && p.ends_with("/pods")).expect(&label);
            let write = at(&seen, |m, _| m == "REGISTRY").expect(&label);
            let attach = at(&seen, |m, p| m == "GET" && p.contains("/attach")).expect(&label);
            assert!(
                secret < list && list < write && write < attach,
                "{label}: secret {secret} list {list} write {write} attach {attach}"
            );
            assert_eq!(registry.records.lock().unwrap().len(), 1, "{label}");
        }
    }

    /// A refused write (`false`) or a write error fails the start: the Job is deleted by the foreground guard, the result
    /// is the ordinary tool failure and the reason is logged. Nothing is fed.
    #[tokio::test]
    async fn a_failed_pod_record_fails_the_start() {
        let log = global_log();
        for (answer, background) in [
            (Ok(false), false),
            (Err("db down".to_string()), false),
            (Ok(false), true),
            (Err("db down".to_string()), true),
        ] {
            let (client, seen) = client_listing(|| vec![addressed_pod("p1", "10.1.2.3")]);
            let registry = marking_registry(&seen);
            *registry.answer.lock().unwrap() = Some(answer.clone());
            let r = runner(client, Some(registry));
            let label = format!("{answer:?} background={background}");
            let mut t = tool();
            t.name = format!("recfail_{}_{}", background, matches!(answer, Ok(false)));
            t.credentials = vec![];
            let result = if background {
                let mut req = start_req();
                req.tool = t.clone();
                match r.start_background(&req).await.unwrap() {
                    StartOutcome::Failed(f) => f,
                    other => panic!("{label}: {other:?}"),
                }
            } else {
                let mut i = inv();
                i.tool = t.name.clone();
                r.attempt(&t, &i, &PrincipalId(uuid::Uuid::new_v4()), &[], None, None)
                    .await
                    .unwrap()
            };
            assert_eq!(
                result,
                JobResult::Error {
                    exit_code: 1,
                    stderr_tail: "the tool could not be run".into()
                },
                "{label}"
            );
            assert!(
                at(&seen, |m, p| m == "GET" && p.contains("/attach")).is_none(),
                "{label}: nothing is fed"
            );
            if !background {
                // The guard deletes the Job (detached), so wait for it.
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while at(&seen, |m, _| m == "DELETE").is_none()
                    && std::time::Instant::now() < deadline
                {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                assert!(
                    at(&seen, |m, p| m == "DELETE" && p.contains("/jobs/")).is_some(),
                    "{label}: Job deleted"
                );
            }
            let text = String::from_utf8_lossy(&log.0.lock().unwrap()).to_string();
            assert!(
                text.contains(
                    "the job's pod address could not be recorded; the job is not started"
                ),
                "{label}: {text}"
            );
        }
    }

    /// A runner built without a registry refuses every token-bearing Job before anything is created.
    #[tokio::test]
    async fn a_runner_without_a_registry_refuses_token_bearing_jobs() {
        let (client, seen) = client_listing(|| vec![addressed_pod("p1", "10.1.2.3")]);
        let r = runner(client, None);
        let mut t = tool();
        t.credentials = vec![];
        let res = r
            .attempt(
                &t,
                &inv(),
                &PrincipalId(uuid::Uuid::new_v4()),
                &[],
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(
            res,
            JobResult::Error {
                exit_code: 1,
                stderr_tail: "the tool could not be run".into()
            }
        );
        let out = r.start_background(&start_req()).await.unwrap();
        assert!(matches!(out, StartOutcome::Failed(_)), "{out:?}");
        assert!(
            seen.lock().unwrap().is_empty(),
            "nothing was sent to the apiserver: {:?}",
            seen.lock().unwrap()
        );
    }

    /// A pod that only carries the job-name label (listed first, with an address) is never recorded or fed; the pod the
    /// Job controls is, whichever order they are listed in. Pods owned by another Job, or not as controller, are skipped too.
    #[tokio::test(start_paused = true)]
    async fn a_foreign_pod_with_the_job_label_is_never_recorded() {
        let foreign = |name: &str| {
            let mut p = addressed_pod(name, "10.9.9.9");
            p["metadata"]
                .as_object_mut()
                .unwrap()
                .remove("ownerReferences");
            p
        };
        let mut other_job = addressed_pod("other", "10.9.9.8");
        other_job["metadata"]["ownerReferences"] = json!([owner("another-job-uid")]);
        let mut not_controller = addressed_pod("weak", "10.9.9.7");
        not_controller["metadata"]["ownerReferences"][0]["controller"] = json!(false);
        let mut not_a_job = addressed_pod("kind", "10.9.9.6");
        not_a_job["metadata"]["ownerReferences"][0]["kind"] = json!("ReplicaSet");
        let real = addressed_pod("real", "10.1.2.3");
        let orders = vec![
            vec![foreign("evil"), real.clone()],
            vec![real.clone(), foreign("evil")],
            vec![
                other_job,
                not_controller,
                not_a_job,
                foreign("evil"),
                real.clone(),
            ],
        ];
        for (i, order) in orders.into_iter().enumerate() {
            let (client, _seen) = client_listing(move || order.clone());
            let registry = FakeRegistry::arc();
            let pods: Api<Pod> = Api::namespaced(client.clone(), "kubeclaw");
            let job = uuid::Uuid::from_u128(7);
            runner(client, Some(registry.clone()))
                .record_pod_address(&pods, "j", "job-uid-1", job)
                .await
                .unwrap();
            assert_eq!(
                registry.records.lock().unwrap().clone(),
                vec![(job, "10.1.2.3".parse().unwrap(), "real-uid".to_string())],
                "order {i}"
            );
        }
        // Only a foreign pod: nothing is ever written (the wait is bounded here by a timeout).
        let (client, _seen) = client_listing(move || vec![foreign("evil")]);
        let registry = FakeRegistry::arc();
        let pods: Api<Pod> = Api::namespaced(client.clone(), "kubeclaw");
        let r = runner(client, Some(registry.clone()));
        let waited = tokio::time::timeout(
            Duration::from_secs(5),
            r.record_pod_address(&pods, "j", "job-uid-1", uuid::Uuid::nil()),
        )
        .await;
        assert!(waited.is_err(), "keeps waiting for the real pod");
        assert!(registry.records.lock().unwrap().is_empty());
    }

    /// The pod that is waited for and fed is the controlled one, not a foreign pod listed first.
    #[tokio::test(start_paused = true)]
    async fn the_waits_and_the_observation_pick_the_owned_pod() {
        let mut foreign = pod_json("Running", running());
        foreign["metadata"]["name"] = json!("evil");
        foreign["metadata"]
            .as_object_mut()
            .unwrap()
            .remove("ownerReferences");
        let mut real = pod_json("Running", running());
        real["metadata"]["name"] = json!("real");
        real["metadata"]["ownerReferences"] = json!([owner("job-uid-1")]);
        let (client, _seen) = client_listing(move || vec![foreign.clone(), real.clone()]);
        let r = runner(client.clone(), None);
        let pods: Api<Pod> = Api::namespaced(client, "kubeclaw");
        match r.wait_for_pod(&pods, "j", "job-uid-1").await.unwrap() {
            PodWait::Running(name) => assert_eq!(name, "real"),
            _ => panic!("expected the owned pod"),
        }
        let listed = r.pods_of("j", "job-uid-1").await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].metadata.name.as_deref(), Some("real"));
        assert!(r.pods_of("j", "another-uid").await.unwrap().is_empty());
    }
}
