//! The real `JobRunner`: mints a capability token, submits a Kubernetes
//! `Job`, attaches to feed the tool its stdin JSON (the same contract
//! `conformance/tool/src/lib.rs` exercises over a Docker pipe), waits for
//! the pod to finish, reads its output back via `pods/log`, and reaps the
//! Job. No warm pod pool for ordinary tools: architecture spec §7.1 accepts
//! the 2-10s+ Job-start latency (warm sandboxes are the separate `warm` path).
//!
//! This directory module holds the runner struct and its trait impl; the
//! rest is split by concern (each file has its own header):
//! `spec` (Job/pod builders), `env` (env names and resolution), `egress`
//! (egress profiles), `foreground` (attach/feed/wait/read), `background`
//! (background Jobs), `exit` (pod exit interpretation), `probe` (access
//! probes), `volumes` (managed volumes) and `warm` (warm sandboxes).
#![deny(ambiguous_glob_imports, ambiguous_glob_reexports)]

use super::{
    credential_ids_skipping, tail, BackgroundStart, BgObservation, DeleteOutcome, JobResult,
    JobRunner, ServiceGrant, StartOutcome, ToolInvocation, ToolManifestRow, WorkspaceAttachment,
    KILLED_EVICTED_PREFIX, OOM_KILLED_REASON, TOOL_OUTPUT_NOT_UTF8, WORKSPACE_NOT_PREPARED,
    TOOL_DELEGATION_MOUNT_PATH, TOOL_IDENTITY_MOUNT_PATH, TOOL_TOKEN_MOUNT_PATH,
    EXEC_INSTALL_CONTAINER_NAME, EXEC_NOT_INSTALLED_PREFIX, NetworkState, TOOL_CONTAINER_NAME,
    WORKSPACE_INIT_CONTAINER_NAME,
};
use anyhow::Context;
use async_trait::async_trait;
use k8s_openapi::api::batch::v1::Job as K8sJob;
use k8s_openapi::api::core::v1::{Event, PersistentVolumeClaim, Pod, Secret};
use k8s_openapi::api::networking::v1::NetworkPolicy;
use kube::api::{
    Api, AttachParams, DeleteParams, ListParams, LogParams, Patch, PatchParams, PostParams,
};
use kube::core::params::PropagationPolicy;
use kubeclaw_broker::{Catalog, CredentialId, KeyRing};
use kubeclaw_proto::GATEWAY_CATALOG_ID;
use kubeclaw_store::task::TaskId;
use kubeclaw_store::PrincipalId;
use std::collections::BTreeMap;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::time::{sleep, timeout};

/// Bounded wait for `activeDeadlineSeconds` plus this much slack, so the
/// coordinator's own timeout always fires strictly after Kubernetes' own
/// deadline enforcement would have — two independent backstops (ours and
/// the cluster's `activeDeadlineSeconds` set in `build_job_spec`) rather
/// than relying on either alone.
pub(crate) const TIMEOUT_SLACK: Duration = Duration::from_secs(15);
const POLL_INTERVAL: Duration = Duration::from_millis(500);

/// The per-task NetworkPolicy settings of the runner: the gate and the ranges a policy never allows (built-ins included).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TaskPolicyConfig {
    pub enabled: bool,
    pub deny: Vec<ipnet::IpNet>,
    /// The ranges a scope's `cidr` target must equal or lie inside.
    pub allow: Vec<ipnet::IpNet>,
}

pub struct K8sJobRunner {
    client: kube::Client,
    namespace: String,
    keyring: KeyRing,
    catalog: Catalog,
    /// The restricted-DNS Service's ClusterIP -- see `build_job_spec`'s
    /// `dns_ip` parameter doc comment for why every tool Job needs this
    /// pinned rather than discovered.
    dns_ip: String,
    /// A14: the coordinator's own image reference for the init
    /// container `build_job_spec` adds (A5) -- see
    /// `CoordinatorConfig::workspace_init_image`'s doc comment.
    workspace_init_image: String,
    /// The operator ceiling on a tool Job's `/tmp`; see `with_scratch_max_mib`.
    scratch_max_mib: u32,
    /// The operator ceiling on a tool Job's `/dev/shm`; see `with_shm_max_mib`.
    shm_max_mib: u32,
    /// The most log bytes a foreground tool Job's output may take; see `with_tool_output_max_bytes`.
    tool_output_max_bytes: usize,
    /// `KUBECLAW_BROKER_PROXY_URL`'s `host:port`; `None` = no proxy injection.
    broker_proxy: Option<String>,
    /// The operator's profiles; empty = no profile applies to any tool.
    egress: std::sync::Arc<crate::egress::EgressProfiles>,
    /// The cached existence check of the base `kubeclaw-sandbox-deny` NetworkPolicy.
    sandbox_ready: ReadyCache,
    /// The `create pods/exec` probe's answer; see `AccessProbe`.
    warm_probe: std::sync::Arc<AccessProbe>,
    /// V13: the `create persistentvolumeclaims` probe's answer (same cache rules as `warm_probe`).
    volume_probe: std::sync::Arc<AccessProbe>,
    /// `KUBECLAW_TASK_NETWORK_POLICIES` and the deny ranges; off by default.
    task_policies: TaskPolicyConfig,
    /// Which `(root, hash, dns)` this process ensured within the last 60 s.
    policy_cache: scope_policy_ops::EnsureCache,
    /// Where a token-bearing Job's pod address and end are written; `None` refuses every such Job (fail closed).
    job_registry: Option<std::sync::Arc<dyn JobRegistry>>,
}

impl K8sJobRunner {
    pub fn new(
        client: kube::Client,
        namespace: String,
        keyring: KeyRing,
        catalog: Catalog,
        dns_ip: String,
        workspace_init_image: String,
    ) -> Self {
        K8sJobRunner {
            client,
            namespace,
            keyring,
            catalog,
            dns_ip,
            workspace_init_image,
            scratch_max_mib: crate::config::DEFAULT_TOOL_SCRATCH_MAX_MIB,
            shm_max_mib: crate::config::DEFAULT_TOOL_SHM_MAX_MIB,
            tool_output_max_bytes: crate::config::DEFAULT_TOOL_OUTPUT_MAX_BYTES,
            broker_proxy: None,
            egress: std::sync::Arc::new(crate::egress::EgressProfiles::default()),
            sandbox_ready: ReadyCache::default(),
            warm_probe: Default::default(),
            volume_probe: Default::default(),
            task_policies: TaskPolicyConfig::default(),
            policy_cache: Default::default(),
            job_registry: None,
        }
    }

    /// The registry that records each token-bearing Job's pod address before anything is fed to it and ends its row.
    pub fn with_job_registry(mut self, registry: std::sync::Arc<dyn JobRegistry>) -> Self {
        self.job_registry = Some(registry);
        self
    }

    /// Sets the per-task NetworkPolicy gate and deny ranges (`KUBECLAW_TASK_NETWORK_POLICIES`, `KUBECLAW_TASK_NETWORK_POLICY_DENY_CIDRS`).
    pub fn with_task_network_policies(mut self, cfg: TaskPolicyConfig) -> Self {
        self.task_policies = cfg;
        self
    }

    /// Asks the API server (a `SelfSubjectAccessReview`) whether the coordinator may `create networkpolicies` (API group networking.k8s.io) in its namespace and logs the answer.
    /// `main` calls this once at startup with the gate on. A denial is a warning, not a startup failure: scoped starts that need a policy are then refused
    /// ("the task's network rules could not be applied"). A timeout or API error is logged by `probe_access` and returns `None`.
    pub async fn probe_task_policies(&self) -> Option<bool> {
        let answer = probe_access(self.client.clone(), &self.namespace, NETWORK_POLICIES).await;
        match answer {
            Some(true) => tracing::info!(namespace = %self.namespace, "the coordinator may create networkpolicies; per-task network policies are available"),
            Some(false) => tracing::warn!(
                namespace = %self.namespace,
                "KUBECLAW_TASK_NETWORK_POLICIES is on but the coordinator may not create networkpolicies (is the task-network-policies component installed?); scoped tools that need a policy will be refused"
            ),
            None => {}
        }
        answer
    }

    /// Asks the API server (a `SelfSubjectAccessReview`, which needs no RBAC of its own) whether the coordinator may
    /// `create pods/exec` in its namespace, logs the answer and caches it for `warm_available`. `main` calls this once at
    /// startup. Ws exec is a GET upgrade, so the Role also needs `get` on `pods/exec` (the `warm-sandboxes` component grants both);
    /// only `create` is probed. A timeout or API error is NOT cached (the answer stays unknown and returns false here);
    /// `warm_available` re-probes lazily.
    pub async fn probe_warm_exec(&self) -> bool {
        let answer = probe_exec_access(self.client.clone(), &self.namespace).await;
        self.warm_probe.record(answer, &self.namespace, "pods/exec");
        answer == Some(true)
    }

    /// V13: asks the API server whether the coordinator may `create persistentvolumeclaims` in its namespace, logs the answer
    /// and caches a definitive one for `volume_available`. `main` calls this once at startup when `KUBECLAW_VOLUMES` is on (with it off `volume_available` probes lazily instead).
    /// A timeout or API error is not cached (unknown, false here; `volume_available` re-probes lazily every 30 s).
    pub async fn probe_volumes(&self) -> bool {
        let answer = probe_access(self.client.clone(), &self.namespace, PERSISTENT_VOLUME_CLAIMS).await;
        self.volume_probe.record(answer, &self.namespace, "persistentvolumeclaims");
        answer == Some(true)
    }

    /// `KUBECLAW_BROKER_PROXY_URL`'s `host:port` (`config.broker_proxy_url`); `None` = no injection.
    pub fn with_broker_proxy(mut self, authority: Option<String>) -> Self {
        self.broker_proxy = authority;
        self
    }

    /// The loaded `KUBECLAW_EGRESS_PROFILES_PATH` file; `main` passes the one `Arc` it logged.
    pub fn with_egress_profiles(mut self, profiles: std::sync::Arc<crate::egress::EgressProfiles>) -> Self {
        self.egress = profiles;
        self
    }

    /// The operator ceiling `KUBECLAW_TOOL_SCRATCH_MAX_MIB`; `main` passes `config.background.scratch_max_mib`.
    pub fn with_scratch_max_mib(mut self, mib: u32) -> Self {
        self.scratch_max_mib = mib;
        self
    }

    /// The operator ceiling `KUBECLAW_TOOL_SHM_MAX_MIB` (spec M7); `main` passes `config.background.shm_max_mib`.
    pub fn with_shm_max_mib(mut self, mib: u32) -> Self {
        self.shm_max_mib = mib;
        self
    }

    /// The operator ceiling `KUBECLAW_TOOL_OUTPUT_MAX_BYTES` on a foreground tool Job's log; `main` passes `config.tool_output_max_bytes`.
    pub fn with_tool_output_max_bytes(mut self, bytes: usize) -> Self {
        self.tool_output_max_bytes = bytes;
        self
    }
}

#[async_trait]
impl JobRunner for K8sJobRunner {
    fn egress_gate(&self, tool: &ToolManifestRow) -> crate::egress::EgressGate {
        egress_gate_of(&self.egress, tool)
    }

    async fn warm_start(&self, spec: &crate::jobs::WarmPodSpec) -> anyhow::Result<()> {
        let tool = &spec.tool;
        // The runner's own locks, as for a per-call sandbox Job.
        crate::jobs::check_sandbox_row(tool, &ServiceGrant::default())?;
        if sandbox_no_network(tool) && !self.sandbox_network_ready().await {
            anyhow::bail!("the sandbox network policy is not ready");
        }
        // The spec's claim decides the pod's egress: a task-scoped warm pod of a scoped run is labelled with the root's task scope and
        // runs under its policy; every other warm pod is unscoped. A refusal (`TargetDenied`, `PolicyFailed`) starts no pod.
        let egress = self.egress_for_scope(tool, &spec.scope).await.map_err(EgressRefusal::into_error)?;
        let pod = build_warm_pod(
            &self.namespace,
            spec,
            &self.dns_ip,
            &self.workspace_init_image,
            self.scratch_max_mib,
            self.shm_max_mib,
            egress,
        )?;
        let pods: Api<Pod> = Api::namespaced(self.client.clone(), &self.namespace);
        match timeout(WARM_CREATE_TIMEOUT, pods.create(&PostParams::default(), &pod)).await {
            Ok(r) => r.map(|_| ()).context("creating the warm sandbox pod"),
            Err(_) => anyhow::bail!("creating the warm sandbox pod timed out after {}s", WARM_CREATE_TIMEOUT.as_secs()),
        }
    }

    async fn warm_wait_running(&self, pod: &str, wait: Duration) -> anyhow::Result<()> {
        let pods: Api<Pod> = Api::namespaced(self.client.clone(), &self.namespace);
        let poll = async {
            let (mut delay, mut errors) = (POLL_INTERVAL, 0u32);
            loop {
                match pods.get(pod).await {
                    Ok(p) => {
                        errors = 0;
                        if p.metadata.deletion_timestamp.is_some() {
                            anyhow::bail!("the warm sandbox pod is being deleted");
                        }
                        match p.status.as_ref().and_then(|s| s.phase.as_deref()) {
                            Some("Running") => return Ok(()),
                            Some(ph @ ("Failed" | "Succeeded")) => anyhow::bail!("the warm sandbox pod ended before it was running ({ph})"),
                            _ => {}
                        }
                    }
                    // A missing pod is fatal; up to 3 consecutive other errors are tolerated.
                    Err(kube::Error::Api(e)) if e.code == 404 => anyhow::bail!("the warm sandbox pod does not exist"),
                    Err(e) => {
                        errors += 1;
                        if errors > 3 {
                            return Err(anyhow::Error::new(e).context("reading the warm sandbox pod"));
                        }
                    }
                }
                sleep(delay).await;
                delay = (delay * 2).min(Duration::from_secs(2));
            }
        };
        match timeout(wait, poll).await {
            Ok(r) => r,
            Err(_) => anyhow::bail!("the warm sandbox pod was not running within {}s", wait.as_secs()),
        }
    }

    /// On an error or timeout the remote executor is NOT killed: it stops by its own `timeout_ms` (and W11 stops the
    /// row). With stderr off, only the kube status message is available to explain a failure.
    async fn warm_exec(
        &self,
        pod: &str,
        spec: Vec<u8>,
        deadline: Duration,
        cap: usize,
    ) -> Result<Vec<u8>, crate::jobs::WarmExecError> {
        use crate::jobs::WarmExecError as E;
        let pods: Api<Pod> = Api::namespaced(self.client.clone(), &self.namespace);
        let call = async {
            let ap = AttachParams::default()
                .container(super::TOOL_CONTAINER_NAME)
                .stdin(true)
                .stdout(true)
                .stderr(false)
                .tty(false);
            let mut attached = pods
                .exec(pod, [format!("{EXEC_MOUNT_PATH}/exec"), "line".to_string()], &ap)
                .await
                .map_err(|e| E::Connection(anyhow::Error::new(e).context("opening pods/exec")))?;
            let mut stdin = attached.stdin().ok_or_else(|| E::Connection(anyhow::anyhow!("no stdin writer")))?;
            let line = warm_exec_line(&spec).map_err(E::Connection)?;
            let stdout = attached.stdout().ok_or_else(|| E::Connection(anyhow::anyhow!("no stdout reader")))?;
            let status = attached.take_status().ok_or_else(|| E::Connection(anyhow::anyhow!("no status channel")))?;
            // Write and read concurrently: a program that answers before it has read everything must not stall on a full pipe.
            // stdin is deliberately NOT shut down or dropped: kube-client ends its message loop (closing the whole
            // websocket, so stdout and the status are never read) on stdin EOF. The executor's `line` form reads
            // up to the newline and does not wait for EOF; the writer lives until the status arrives (`stdin` is
            // dropped only when this block ends).
            let write = async {
                stdin.write_all(&line).await?;
                stdin.flush().await?;
                Ok::<(), std::io::Error>(())
            };
            let read = read_capped(stdout, cap);
            let (w, out) = tokio::join!(write, read);
            let out = match out {
                Err(E::OutputTooLarge) => {
                    attached.abort();
                    return Err(E::OutputTooLarge);
                }
                other => other?,
            };
            // The status is awaited (within the deadline) before a write error is reported: when the executor refused
            // or died, the kube status message says why, and it is more useful than "broken pipe".
            let st = status.await;
            match st {
                Some(st) if st.status.as_deref() == Some("Success") => {}
                Some(st) => return Err(E::Status(st.message.unwrap_or_else(|| st.reason.unwrap_or_default()))),
                None if w.is_ok() => return Err(E::Status("no exec status was reported".into())),
                None => {}
            }
            w.map_err(|e| E::Connection(anyhow::Error::new(e).context("writing the spec to stdin")))?;
            Ok(out)
        };
        match timeout(deadline, call).await {
            Ok(r) => r,
            Err(_) => Err(E::Deadline),
        }
    }

    async fn warm_delete(&self, pod: &str) -> anyhow::Result<()> {
        let pods: Api<Pod> = Api::namespaced(self.client.clone(), &self.namespace);
        let dp = DeleteParams { grace_period_seconds: Some(5), ..DeleteParams::default() };
        match pods.delete(pod, &dp).await {
            Ok(_) => Ok(()),
            Err(kube::Error::Api(e)) if e.code == 404 => Ok(()),
            Err(e) => Err(anyhow::Error::new(e).context("deleting the warm sandbox pod")),
        }
    }

    async fn warm_pod_exists(&self, pod: &str) -> anyhow::Result<bool> {
        let pods: Api<Pod> = Api::namespaced(self.client.clone(), &self.namespace);
        match pods.get_opt(pod).await {
            Ok(p) => Ok(p.is_some()),
            Err(e) => Err(anyhow::Error::new(e).context("reading the warm sandbox pod")),
        }
    }

    async fn warm_pods(&self) -> anyhow::Result<Vec<crate::jobs::WarmPod>> {
        let pods: Api<Pod> = Api::namespaced(self.client.clone(), &self.namespace);
        let list = pods
            .list(&ListParams::default().labels(crate::jobs::WARM_POD_SELECTOR))
            .await
            .context("listing warm sandbox pods")?;
        Ok(list.items.iter().map(warm_pod_of).collect())
    }

    fn warm_available(&self) -> bool {
        self.warm_probe.available(&self.client, &self.namespace, PODS_EXEC)
    }

    async fn task_policy_ensure(&self, root: uuid::Uuid, set: &scope_policy::PolicySet) -> anyhow::Result<()> {
        self.ensure_policies_at(root, set, std::time::Instant::now()).await
    }

    async fn task_policies(&self) -> anyhow::Result<Vec<crate::jobs::TaskPolicy>> {
        self.list_policies().await
    }

    async fn task_policy_delete(&self, name: &str) -> anyhow::Result<()> {
        self.delete_policy(name).await
    }

    async fn tool_jobs(&self) -> anyhow::Result<crate::jobs::ToolJobList> {
        self.list_tool_jobs().await
    }

    async fn volume_create(&self, spec: &crate::jobs::VolumeSpec) -> anyhow::Result<()> {
        use crate::jobs::{VOLUME_CLASS_LABEL, VOLUME_ID_LABEL, VOLUME_LABEL};
        anyhow::ensure!(
            spec.pvc_name == crate::jobs::volume_pvc_name(spec.volume_id),
            "the PVC name '{}' does not match volume id {}",
            spec.pvc_name,
            spec.volume_id
        );
        let mut pvc_spec = serde_json::json!({
            "accessModes": ["ReadWriteOnce"],
            "resources": { "requests": { "storage": format!("{}Mi", spec.size_mib) } }
        });
        if let Some(sc) = &spec.storage_class {
            pvc_spec["storageClassName"] = serde_json::json!(sc);
        }
        let pvc: PersistentVolumeClaim = serde_json::from_value(serde_json::json!({
            "apiVersion": "v1",
            "kind": "PersistentVolumeClaim",
            "metadata": {
                "name": spec.pvc_name,
                "namespace": self.namespace,
                "labels": {
                    VOLUME_LABEL: "true",
                    VOLUME_ID_LABEL: spec.volume_id.to_string(),
                    VOLUME_CLASS_LABEL: spec.class,
                }
            },
            "spec": pvc_spec
        }))
        .context("building the PVC")?;
        let api: Api<PersistentVolumeClaim> = Api::namespaced(self.client.clone(), &self.namespace);
        match timeout(SANDBOX_GET_TIMEOUT, api.create(&PostParams::default(), &pvc)).await {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(kube::Error::Api(e))) if e.code == 409 => {
                // Adopt only our own PVC (a crash between PVC create and the row update, or a retry).
                let existing = timeout(SANDBOX_GET_TIMEOUT, get_or_none(&api, &spec.pvc_name))
                    .await
                    .map_err(|_| anyhow::anyhow!("reading the existing PVC timed out"))?
                    .context("reading the existing PVC")?;
                let id = spec.volume_id.to_string();
                match existing {
                    Some(p) if p.metadata.deletion_timestamp.is_some() => {
                        anyhow::bail!("the PVC '{}' is terminating; retry", spec.pvc_name)
                    }
                    Some(p) if p.metadata.labels.as_ref().and_then(|l| l.get(VOLUME_ID_LABEL)).map(String::as_str) == Some(id.as_str()) => Ok(()),
                    Some(_) => anyhow::bail!("a PVC named '{}' exists and belongs to another volume", spec.pvc_name),
                    // Deleted between the create and the get: let the caller retry.
                    None => anyhow::bail!("the PVC '{}' vanished while being adopted; retry", spec.pvc_name),
                }
            }
            Ok(Err(e)) => Err(anyhow::Error::new(e).context("creating the PVC")),
            Err(_) => anyhow::bail!("creating the PVC timed out after {}s", SANDBOX_GET_TIMEOUT.as_secs()),
        }
    }

    async fn volume_delete(&self, name: &str) -> anyhow::Result<()> {
        // Refuse a foreign name before any API call.
        anyhow::ensure!(
            crate::jobs::is_managed_pvc_name(name),
            "refusing to delete '{name}': not a managed volume name"
        );
        let api: Api<PersistentVolumeClaim> = Api::namespaced(self.client.clone(), &self.namespace);
        let existing = timeout(SANDBOX_GET_TIMEOUT, get_or_none(&api, name))
            .await
            .map_err(|_| anyhow::anyhow!("reading the PVC timed out"))?
            .context("reading the PVC")?;
        let Some(pvc) = existing else { return Ok(()) };
        let labels = pvc.metadata.labels.clone().unwrap_or_default();
        crate::jobs::check_managed_pvc(name, &labels)?;
        // Only the object we just checked (a same-named PVC created after the GET is another one).
        let params = DeleteParams {
            preconditions: pvc.metadata.uid.clone().map(|uid| kube::api::Preconditions { uid: Some(uid), resource_version: None }),
            ..DeleteParams::default()
        };
        match timeout(SANDBOX_GET_TIMEOUT, api.delete(name, &params)).await {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(kube::Error::Api(e))) if e.code == 404 => Ok(()),
            Ok(Err(e)) => Err(anyhow::Error::new(e).context("deleting the PVC")),
            Err(_) => anyhow::bail!("deleting the PVC timed out after {}s", SANDBOX_GET_TIMEOUT.as_secs()),
        }
    }

    async fn volume_exists(&self, name: &str) -> anyhow::Result<bool> {
        let api: Api<PersistentVolumeClaim> = Api::namespaced(self.client.clone(), &self.namespace);
        let r = timeout(SANDBOX_GET_TIMEOUT, get_or_none(&api, name))
            .await
            .map_err(|_| anyhow::anyhow!("reading the PVC timed out"))?
            .context("reading the PVC")?;
        Ok(r.is_some())
    }

    async fn volumes(&self) -> anyhow::Result<Vec<crate::jobs::ManagedPvc>> {
        let api: Api<PersistentVolumeClaim> = Api::namespaced(self.client.clone(), &self.namespace);
        let list = timeout(SANDBOX_GET_TIMEOUT, api.list(&ListParams::default().labels("kubeclaw.io/volume=true")))
            .await
            .map_err(|_| anyhow::anyhow!("listing PVCs timed out"))?
            .context("listing managed PVCs")?;
        Ok(list.items.iter().map(managed_pvc_of).collect())
    }

    async fn volume_claim_info(&self, name: &str) -> anyhow::Result<Option<crate::jobs::ClaimInfo>> {
        let api: Api<PersistentVolumeClaim> = Api::namespaced(self.client.clone(), &self.namespace);
        let r = timeout(SANDBOX_GET_TIMEOUT, get_or_none(&api, name))
            .await
            .map_err(|_| anyhow::anyhow!("reading the PVC timed out"))?
            .context("reading the PVC")?;
        Ok(r.map(|p| crate::jobs::ClaimInfo {
            access_modes: p.spec.and_then(|s| s.access_modes).unwrap_or_default(),
            labels: p.metadata.labels.unwrap_or_default(),
        }))
    }

    async fn pods_with_volume(&self, id: uuid::Uuid) -> anyhow::Result<usize> {
        let pods: Api<Pod> = Api::namespaced(self.client.clone(), &self.namespace);
        let list = timeout(SANDBOX_GET_TIMEOUT, pods.list(&ListParams::default().labels("kubeclaw.io/volumes=true")))
            .await
            .map_err(|_| anyhow::anyhow!("listing pods timed out"))?
            .context("listing pods with managed volumes")?;
        Ok(list.items.iter().filter(|p| pod_has_volume(p, id)).count())
    }

    async fn volume_release_barrier(&self, job_name: &str, ids: &[uuid::Uuid], wait: Duration) -> anyhow::Result<bool> {
        let jobs: Api<K8sJob> = Api::namespaced(self.client.clone(), &self.namespace);
        let pods: Api<Pod> = Api::namespaced(self.client.clone(), &self.namespace);
        let deadline = tokio::time::Instant::now() + wait;
        // Every call is bounded by 5 s and by what remains of the deadline.
        let bound = || SANDBOX_GET_TIMEOUT.min(deadline.saturating_duration_since(tokio::time::Instant::now())).max(Duration::from_millis(1));
        // Idempotent: the call's cleanup guard issues the same delete, and a 404 is fine.
        let delete = || async {
            match timeout(bound(), jobs.delete(job_name, &foreground_delete_params())).await {
                Ok(Ok(_)) => {}
                Ok(Err(kube::Error::Api(e))) if e.code == 404 => {}
                Ok(Err(e)) => tracing::warn!(error = %e, job = job_name, "release barrier: deleting the Job failed; retrying"),
                Err(_) => tracing::warn!(job = job_name, "release barrier: deleting the Job timed out; retrying"),
            }
        };
        delete().await;
        // "Clear" must be seen twice, at least one poll interval apart: a Job create that was in flight when the delete landed
        // could still appear after the first clear reading.
        let mut clear_since: Option<tokio::time::Instant> = None;
        loop {
            // A failed or timed-out read is "not clear yet", never "clear".
            let mut clear = false;
            match timeout(bound(), get_or_none(&jobs, job_name)).await {
                Ok(Ok(None)) => {
                    // One list for all ids.
                    if let Ok(Ok(list)) = timeout(bound(), pods.list(&ListParams::default().labels("kubeclaw.io/volumes=true"))).await {
                        clear = !list.items.iter().any(|p| ids.iter().any(|id| pod_has_volume(p, *id)));
                    }
                }
                // Still there and nobody is deleting it (the first delete failed): ask again.
                Ok(Ok(Some(j))) if j.metadata.deletion_timestamp.is_none() => delete().await,
                Ok(Ok(Some(_))) | Ok(Err(_)) | Err(_) => {}
            }
            if !clear {
                clear_since = None;
            } else {
                match clear_since {
                    Some(t) if t.elapsed() >= POLL_INTERVAL => return Ok(true),
                    Some(_) => {}
                    None => clear_since = Some(tokio::time::Instant::now()),
                }
            }
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                return Ok(false);
            }
            sleep(POLL_INTERVAL.min(left)).await;
        }
    }

    fn volume_available(&self) -> bool {
        self.volume_probe.available(&self.client, &self.namespace, PERSISTENT_VOLUME_CLAIMS)
    }

    async fn sandbox_network_ready(&self) -> bool {
        self.sandbox_network_state().await == super::NetworkState::Ready
    }

    async fn sandbox_network_state(&self) -> super::NetworkState {
        let now = std::time::Instant::now();
        self.sandbox_ready
            .get_state(now, std::time::Instant::now, || async {
                let api: Api<NetworkPolicy> = Api::namespaced(self.client.clone(), &self.namespace);
                match timeout(SANDBOX_GET_TIMEOUT, api.get_opt(SANDBOX_DENY_POLICY)).await {
                    Ok(r) => r.map(|p| p.is_some()).map_err(|e| e.to_string()),
                    Err(_) => Err(format!("timed out after {SANDBOX_GET_TIMEOUT:?}")),
                }
            })
            .await
    }

    async fn run(
        &self,
        tool: &ToolManifestRow,
        inv: &ToolInvocation,
        principal: &PrincipalId,
        attachments: &[WorkspaceAttachment],
        delegation: Option<&str>,
        identity: Option<&str>,
    ) -> anyhow::Result<JobResult> {
        self.run_inner(
            tool,
            inv,
            principal,
            attachments,
            delegation,
            identity,
            &ServiceGrant::default(),
        )
        .await
    }

    async fn run_with_services(
        &self,
        tool: &ToolManifestRow,
        inv: &ToolInvocation,
        principal: &PrincipalId,
        attachments: &[WorkspaceAttachment],
        delegation: Option<&str>,
        identity: Option<&str>,
        services: &ServiceGrant,
    ) -> anyhow::Result<JobResult> {
        self.run_inner(
            tool,
            inv,
            principal,
            attachments,
            delegation,
            identity,
            services,
        )
        .await
    }

    async fn start_background(&self, req: &BackgroundStart) -> anyhow::Result<StartOutcome> {
        self.start_bg(req).await
    }

    async fn observe_background(&self, task: TaskId) -> anyhow::Result<BgObservation> {
        let name = bg_job_name(task);
        let jobs: Api<K8sJob> = Api::namespaced(self.client.clone(), &self.namespace);
        let job = match jobs.get(&name).await {
            Ok(j) => Some(j),
            Err(kube::Error::Api(e)) if e.code == 404 => None,
            Err(e) => return Err(anyhow::Error::new(e).context("reading the background Job")), // never a state
        };
        let pods = match job.as_ref().and_then(|j| j.metadata.uid.as_deref()) {
            Some(uid) => self.pods_of(&name, uid).await?,
            None => Vec::new(),
        };
        let mut obs = classify_background(job.as_ref(), &pods);
        let mut evicted = (obs == BgObservation::PodLost)
            .then(|| pods.first().and_then(pod_evicted))
            .flatten();
        // An exit-0 evicted pod is `Succeeded` with no reason: only the kubelet's Event records the eviction.
        if matches!(obs, BgObservation::Finished { .. }) {
            if let Some(pod_name) = pods.first().and_then(|p| p.metadata.name.as_deref()) {
                let event = self.eviction_event(pod_name).await;
                obs = finished_but_evicted(obs, event.as_deref());
                evicted = event;
            }
        }
        if let Some(message) = evicted {
            tracing::warn!(
                job = %name,
                message = %message,
                "the background tool's pod was evicted by the kubelet (scratch overrun or node pressure)"
            );
        }
        Ok(obs)
    }

    async fn collect_background(&self, task: TaskId) -> anyhow::Result<JobResult> {
        let name = bg_job_name(task);
        let jobs: Api<K8sJob> = Api::namespaced(self.client.clone(), &self.namespace);
        let uid = match jobs.get(&name).await {
            Ok(j) => j.metadata.uid,
            Err(kube::Error::Api(e)) if e.code == 404 => None,
            Err(e) => return Err(anyhow::Error::new(e).context("reading the background Job")),
        };
        let pods = match uid {
            Some(uid) => self.pods_of(&name, &uid).await?,
            None => Vec::new(),
        };
        let Some(pod) = pods.first() else {
            return Ok(JobResult::Error {
                exit_code: 1,
                stderr_tail: crate::task::background_text::TOOL_COULD_NOT_BE_RUN.to_string(),
            });
        };
        // A racing observation (the container has not terminated yet): an error, so the caller retries.
        let MainState::Terminated { exit_code, reason } = main_state(pod) else {
            anyhow::bail!("the background Job's main container has not terminated");
        };
        let pod_name = pod.metadata.name.clone().context("pod had no name")?;
        let api: Api<Pod> = Api::namespaced(self.client.clone(), &self.namespace);
        let read = api
            .logs(
                &pod_name,
                &LogParams {
                    container: Some(super::TOOL_CONTAINER_NAME.to_string()),
                    limit_bytes: Some(BACKGROUND_LOG_LIMIT_BYTES as i64 + 1), // +1: detects "more than the cap"
                    ..LogParams::default()
                },
            )
            .await;
        // Unlike the foreground path, an oversized or unreadable log wins over an OOM kill here (pinned behaviour).
        log_read_to_result(exit_code, reason.as_deref(), read, BACKGROUND_LOG_LIMIT_BYTES)
    }

    async fn delete_background(&self, task: TaskId) -> anyhow::Result<DeleteOutcome> {
        let jobs: Api<K8sJob> = Api::namespaced(self.client.clone(), &self.namespace);
        let params = DeleteParams {
            propagation_policy: Some(PropagationPolicy::Background),
            ..DeleteParams::default()
        };
        match jobs.delete(&bg_job_name(task), &params).await {
            Ok(_) => Ok(DeleteOutcome::Deleted),
            Err(kube::Error::Api(e)) if e.code == 404 => Ok(DeleteOutcome::NotFound),
            Err(e) => Err(anyhow::Error::new(e).context("deleting the background Job")),
        }
    }
}

mod background;
mod egress;
mod env;
mod exit;
mod foreground;
#[cfg(test)]
mod guard_tests;
mod pod_record;
mod probe;
#[cfg(test)]
mod scope_egress_tests;
#[cfg(test)]
mod scope_sweep_tests;
pub mod scope_policy;
mod scope_policy_ops;
mod tool_jobs;
mod spec;
mod volumes;
mod warm;

use egress::*;
use env::*;
use exit::*;
use foreground::*;
use probe::*;
use spec::*;
use volumes::*;
use warm::*;

pub use env::tool_job_name;
pub use pod_record::{JobRegistry, PgJobRegistry};
pub use egress::EgressChoice;
pub use spec::{build_job_spec, build_job_spec_with, build_warm_pod, BackgroundSpec};
pub use scope_policy_ops::{policy_forbidden, render as render_policy_metrics};
pub(crate) use scope_policy_ops::set_active as set_policies_active;
pub use warm::warm_forbidden;
pub(crate) use egress::{egress_gate_of, warm_policy_failed, warm_scope_refusal};
pub(crate) use exit::tool_job_failed;
pub(crate) use warm::warm_exec_line;
