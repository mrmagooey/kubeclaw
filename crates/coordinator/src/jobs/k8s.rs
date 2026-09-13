//! The real `JobRunner`: mints a capability token, submits a Kubernetes
//! `Job`, attaches to feed the tool its stdin JSON and collect stdout/
//! stderr (the same contract `conformance/tool/src/lib.rs` exercises over a
//! Docker pipe — this is that same contract over a real cluster), waits for
//! the pod to finish, and reaps the Job. No warm pod pool: architecture spec
//! §7.1 accepts the 2-10s+ Job-start latency this implies and explicitly
//! defers a pool "until a real workload demands it measured, not guessed".

use super::{
    credential_ids, tail, JobResult, JobRunner, ToolInvocation, ToolManifestRow,
    TOOL_TOKEN_MOUNT_PATH,
};
use anyhow::Context;
use async_trait::async_trait;
use k8s_openapi::api::batch::v1::Job as K8sJob;
use k8s_openapi::api::core::v1::{Pod, Secret};
use kube::api::{Api, AttachParams, DeleteParams, PostParams};
use kube::core::params::PropagationPolicy;
use kubeclaw_broker::{Catalog, CredentialId, KeyRing};
use kubeclaw_store::PrincipalId;
use std::collections::BTreeMap;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::{sleep, timeout};

/// Bounded wait for `activeDeadlineSeconds` plus this much slack, so the
/// coordinator's own timeout always fires strictly after Kubernetes' own
/// deadline enforcement would have — two independent backstops (ours and
/// the cluster's `activeDeadlineSeconds` set in `build_job_spec`) rather
/// than relying on either alone.
const TIMEOUT_SLACK: Duration = Duration::from_secs(15);
const POLL_INTERVAL: Duration = Duration::from_millis(500);

/// For each credential the tool declares, look up its catalog entry and
/// fold in that entry's `base_url_envs` — the env vars a tool's own SDK
/// reads to find the broker instead of the real upstream (architecture spec
/// §5.1, `crates/broker/src/catalog.rs`). A tool naming a credential with no
/// matching catalog entry is a registry/catalog mismatch — an operator
/// error, not something to silently drop and let the tool discover at
/// runtime via a missing env var it can't explain.
fn resolve_base_url_envs(
    catalog: &Catalog,
    tool: &ToolManifestRow,
) -> anyhow::Result<BTreeMap<String, String>> {
    let mut envs = BTreeMap::new();
    for credential in &tool.credentials {
        let entry = catalog
            .entries
            .iter()
            .find(|e| &e.id == credential)
            .with_context(|| {
                format!(
                    "tool '{}' declares credential '{credential}', which has no catalog entry",
                    tool.name
                )
            })?;
        for (env_name, base_url) in &entry.base_url_envs {
            envs.insert(env_name.clone(), base_url.clone());
        }
    }
    Ok(envs)
}

/// Sanitizes a tool name, a turn id fragment, and the per-attempt `job_id`
/// into a valid Kubernetes object name (`[a-z0-9-]`, max 63 chars, DNS-1123
/// label rules) — `tool.name` is already constrained to `^[a-z0-9_]+$` by
/// `manifest-tool.schema.json`, so the only translation needed there is
/// underscore-to-hyphen.
///
/// `job_id` must be folded in: the stated concurrency model runs a model's
/// parallel tool-call batch concurrently (Task 4's "Interfaces" note), so
/// two calls to the same tool within one turn are routine, not an edge
/// case. A name derived from `tool_name` + `turn_id` alone is identical for
/// both, and the second `jobs.create()` fails `AlreadyExists` — silently
/// breaking one of the two calls.
///
/// Uniqueness has to survive the 63-char truncation *by construction*, not
/// by luck of tool-name length. `manifest-tool.schema.json`'s pattern
/// (`^[a-z0-9_]+$`) sets no `maxLength`, so a long tool name is accepted by
/// the registry today. A naive "format the whole thing, then truncate the
/// tail" scheme cuts whatever's most recently appended first — here,
/// `job_part`, the one thing that actually distinguishes two parallel
/// calls to the same tool in the same turn — so a tool name of roughly
/// `63 - len("kubeclaw-tool-") = 49` characters or more silently drops
/// both `turn_part` and `job_part`, and the collision this function exists
/// to prevent comes right back. Reserving `turn_part` and `job_part`'s
/// budget first and truncating only `tool_part` to whatever's left makes
/// that impossible: the suffix that guarantees uniqueness is never the
/// part that gets cut.
fn job_name(tool_name: &str, turn_id: &str, job_id: &str) -> String {
    const PREFIX: &str = "kubeclaw-tool-";
    const MAX_LEN: usize = 63;

    let turn_part: String = turn_id
        .chars()
        .filter(|c| c.is_alphanumeric())
        .take(8)
        .collect();
    let job_part: String = job_id
        .chars()
        .filter(|c| c.is_alphanumeric())
        .take(8)
        .collect();

    // Two literal '-' separators plus the two fixed-budget parts above are
    // reserved unconditionally; only `tool_part` gives up length.
    let reserved = PREFIX.len() + 1 + turn_part.len() + 1 + job_part.len();
    let tool_budget = MAX_LEN.saturating_sub(reserved);
    let tool_part: String = tool_name
        .replace('_', "-")
        .chars()
        .take(tool_budget)
        .collect();

    let name = format!("{PREFIX}{tool_part}-{turn_part}-{job_part}").to_lowercase();
    debug_assert!(
        name.len() <= MAX_LEN,
        "job name must fit the 63-char DNS-1123 limit by construction: {name:?} ({} chars)",
        name.len()
    );
    name
}

/// Builds the `Job` this tool invocation will run as. Pure and synchronous —
/// no cluster access — which is what makes every T3 posture requirement
/// (Step 6) assertable without a live Kubernetes API. Constructed via
/// `serde_json::json!` and deserialized into the typed `k8s_openapi::Job`
/// rather than built field-by-field with the typed builders: the typed
/// structs are enormous (every field is `Option`-wrapped, several are
/// themselves multi-field structs), and going through JSON keeps this
/// function reading like the manifest YAML an operator would otherwise
/// write by hand, which is exactly what this function exists to make sure
/// no one has to.
pub fn build_job_spec(
    namespace: &str,
    job_id: &str,
    tool: &ToolManifestRow,
    inv: &ToolInvocation,
    token_secret_name: &str,
    base_url_envs: &BTreeMap<String, String>,
) -> anyhow::Result<k8s_openapi::api::batch::v1::Job> {
    let name = job_name(&tool.name, &inv.turn_id, job_id);

    let mut volumes = vec![serde_json::json!({
        "name": "token",
        // Kubernetes Secret volumes are always root:root-owned; there is no
        // way to change the owning UID, only the *group*, via the pod's
        // `fsGroup` below. 0440 (group-readable) plus `fsGroup: 65532`
        // matching `runAsUser: 65532` is the exact combination the broker's
        // own signing-key mount already proved works against a live cluster
        // (e2e/manifests/broker.yaml) — `defaultMode: 0400` here would leave
        // a non-root tool unable to read its own token at all.
        "secret": { "secretName": token_secret_name, "defaultMode": 0o440 }
    })];
    let mut volume_mounts = vec![serde_json::json!({
        "name": "token",
        "mountPath": TOOL_TOKEN_MOUNT_PATH,
        "subPath": "token",
        "readOnly": true
    })];
    if tool.needs_workspace {
        volumes.push(serde_json::json!({ "name": "workspace", "emptyDir": {} }));
        volume_mounts.push(serde_json::json!({ "name": "workspace", "mountPath": inv.workspace }));
    }

    let env: Vec<serde_json::Value> = base_url_envs
        .iter()
        .map(|(k, v)| serde_json::json!({ "name": k, "value": v }))
        .collect();

    let job_json = serde_json::json!({
        "apiVersion": "batch/v1",
        "kind": "Job",
        "metadata": { "name": name, "namespace": namespace },
        "spec": {
            "backoffLimit": 0,
            "activeDeadlineSeconds": tool.timeout_seconds,
            "template": {
                "metadata": {
                    // `kubeclaw.io/workload: "true"` is load-bearing, not
                    // decorative: it is the exact podSelector the single
                    // static NetworkPolicy (e2e/manifests/networkpolicy.yaml)
                    // matches on. A pod selected by *no* NetworkPolicy has
                    // unrestricted egress in Kubernetes — not blocked — so
                    // omitting this label would leave the untrusted tier
                    // with no egress restriction at all. `tier` and `tool`
                    // are observability-only; if either file changes its
                    // selector, the other must change too.
                    "labels": {
                        "kubeclaw.io/workload": "true",
                        "kubeclaw.io/tier": "t3",
                        "kubeclaw.io/tool": tool.name
                    }
                },
                "spec": {
                    "automountServiceAccountToken": false,
                    "restartPolicy": "Never",
                    "securityContext": {
                        "runAsNonRoot": true,
                        "runAsUser": 65532,
                        "runAsGroup": 65532,
                        // Must equal runAsUser/runAsGroup: this is what
                        // lets the non-root container actually read the
                        // root:root-owned Secret volume mounted below (see
                        // the token volume's comment).
                        "fsGroup": 65532,
                        "seccompProfile": { "type": "RuntimeDefault" }
                    },
                    "containers": [{
                        "name": "tool",
                        "image": tool.image,
                        "stdin": true,
                        "stdinOnce": true,
                        "tty": false,
                        "env": env,
                        "resources": tool.resources,
                        "securityContext": {
                            "readOnlyRootFilesystem": true,
                            "allowPrivilegeEscalation": false,
                            "capabilities": { "drop": ["ALL"] }
                        },
                        "volumeMounts": volume_mounts
                    }],
                    "volumes": volumes
                }
            }
        }
    });

    serde_json::from_value(job_json).context("building Job spec")
}

/// Turns a finished attempt's raw exit code and captured stdio into the
/// `JobResult` the turn loop sees. Never called for a Job that timed out —
/// that path in `run()` returns `JobResult::Timeout` directly, without ever
/// reaching this function, which is what keeps the two states distinct at
/// the type level rather than by convention.
fn interpret_completion(exit_code: i32, stdout: &str, stderr: &str) -> JobResult {
    let stderr_tail = tail(stderr, 50);
    if exit_code != 0 {
        return JobResult::Error {
            exit_code,
            stderr_tail,
        };
    }
    match serde_json::from_str::<serde_json::Value>(stdout.trim()) {
        Ok(value) => JobResult::Ok(value),
        Err(_) => JobResult::Error {
            exit_code: 0,
            stderr_tail,
        },
    }
}

/// Guarantees the Job and its token Secret are reaped no matter how
/// `attempt()` exits — success, an early `?` (a catalog mismatch, a bad
/// spec, a failed `create`), or the pod's whole future being dropped
/// mid-flight when `run()`'s outer `timeout` elapses. A plain "reap at the
/// end of the function" sequence only runs on the paths that reach it: an
/// early return skips it, and a future that is cancelled by `tokio::time::
/// timeout` is dropped without running anything sequenced after its next
/// await point, so nothing "at the end" ever executes at all. `Drop` runs
/// on every one of those paths, so it's the only place this can live.
/// `Drop::drop` can't `.await`, so it hands the actual deletes to a
/// detached task — best-effort, same as the reap this replaces (both
/// discard the `Result`), but now unconditional rather than
/// happy-path-only. Architecture spec §7.2 requires a timed-out attempt to
/// end in "Job reaped"; this is what makes that true.
struct JobCleanupGuard {
    jobs: Api<K8sJob>,
    secrets: Api<Secret>,
    job_name: Option<String>,
    secret_name: String,
}

impl Drop for JobCleanupGuard {
    fn drop(&mut self) {
        let reap_params = DeleteParams {
            propagation_policy: Some(PropagationPolicy::Background),
            ..DeleteParams::default()
        };
        let jobs = self.jobs.clone();
        let secrets = self.secrets.clone();
        let job_name = self.job_name.take();
        let secret_name = self.secret_name.clone();
        tokio::spawn(async move {
            if let Some(job_name) = job_name {
                let _ = jobs.delete(&job_name, &reap_params).await;
            }
            let _ = secrets.delete(&secret_name, &reap_params).await;
        });
    }
}

pub struct K8sJobRunner {
    client: kube::Client,
    namespace: String,
    keyring: KeyRing,
    catalog: Catalog,
}

impl K8sJobRunner {
    pub fn new(
        client: kube::Client,
        namespace: String,
        keyring: KeyRing,
        catalog: Catalog,
    ) -> Self {
        K8sJobRunner {
            client,
            namespace,
            keyring,
            catalog,
        }
    }

    async fn attempt(
        &self,
        tool: &ToolManifestRow,
        inv: &ToolInvocation,
        principal: &PrincipalId,
    ) -> anyhow::Result<JobResult> {
        let job_id = uuid::Uuid::new_v4().to_string();
        let secret_name = format!("kubeclaw-tool-token-{job_id}");

        // Mint naming exactly the manifest's declared credentials (Step 2's
        // security property) and stage it as a Secret — the volume
        // `build_job_spec` mounts read-only at the fixed token path.
        let creds: Vec<CredentialId> = credential_ids(tool);
        let token = self.keyring.mint(
            &job_id,
            &principal.0.to_string(),
            &creds,
            Duration::from_secs(tool.timeout_seconds as u64 + TIMEOUT_SLACK.as_secs()),
        )?;

        let secrets: Api<Secret> = Api::namespaced(self.client.clone(), &self.namespace);
        let secret_json = serde_json::json!({
            "apiVersion": "v1", "kind": "Secret",
            "metadata": { "name": secret_name, "namespace": self.namespace },
            "stringData": { "token": token }
        });
        secrets
            .create(
                &PostParams::default(),
                &serde_json::from_value(secret_json)?,
            )
            .await
            .context("creating capability token Secret")?;

        let jobs: Api<K8sJob> = Api::namespaced(self.client.clone(), &self.namespace);
        // The Secret now exists in the cluster. From here on, every exit
        // path — an early `?` below, a normal return, or this whole future
        // being dropped when `run()`'s outer timeout elapses — must reap
        // it (and the Job, once created). `JobCleanupGuard::drop` is the
        // only place that runs on all three, so it owns cleanup from here;
        // there is no cleanup call left at the end of this function.
        let mut guard = JobCleanupGuard {
            jobs: jobs.clone(),
            secrets: secrets.clone(),
            job_name: None,
            secret_name: secret_name.clone(),
        };

        let base_url_envs = resolve_base_url_envs(&self.catalog, tool)?;
        let job_spec = build_job_spec(
            &self.namespace,
            &job_id,
            tool,
            inv,
            &secret_name,
            &base_url_envs,
        )?;
        let job_name = job_spec
            .metadata
            .name
            .clone()
            .context("Job spec had no name")?;
        jobs.create(&PostParams::default(), &job_spec)
            .await
            .context("creating tool Job")?;
        guard.job_name = Some(job_name.clone());

        self.run_and_collect(&job_name, inv).await
    }

    /// Waits for the Job's pod to exist and start, attaches to feed it the
    /// invocation JSON on stdin and drain stdout/stderr (mirroring
    /// `conformance/tool`'s Docker-pipe approach over the real cluster
    /// attach API instead), then waits for the container to actually
    /// terminate so its exit code is available. The whole sequence runs
    /// under `run()`'s single outer timeout — a pod that never leaves
    /// `Pending` (no node, image pull stuck) times out exactly the same way
    /// a started-but-hung tool process does.
    async fn run_and_collect(
        &self,
        job_name: &str,
        inv: &ToolInvocation,
    ) -> anyhow::Result<JobResult> {
        let pods: Api<Pod> = Api::namespaced(self.client.clone(), &self.namespace);
        let pod_name = self.wait_for_pod(&pods, job_name).await?;
        let (stdout, stderr) = self.attach_and_drain(&pods, &pod_name, inv).await?;
        let exit_code = self.wait_for_exit_code(&pods, &pod_name).await?;
        Ok(interpret_completion(exit_code, &stdout, &stderr))
    }

    async fn wait_for_pod(&self, pods: &Api<Pod>, job_name: &str) -> anyhow::Result<String> {
        loop {
            let list = pods
                .list(&kube::api::ListParams::default().labels(&format!("job-name={job_name}")))
                .await?;
            if let Some(pod) = list.items.into_iter().next() {
                let phase = pod
                    .status
                    .as_ref()
                    .and_then(|s| s.phase.clone())
                    .unwrap_or_default();
                if phase == "Running" || phase == "Succeeded" || phase == "Failed" {
                    return pod.metadata.name.context("pod had no name");
                }
            }
            sleep(POLL_INTERVAL).await;
        }
    }

    async fn attach_and_drain(
        &self,
        pods: &Api<Pod>,
        pod_name: &str,
        inv: &ToolInvocation,
    ) -> anyhow::Result<(String, String)> {
        let mut attached = pods
            .attach(
                pod_name,
                &AttachParams::default()
                    .stdin(true)
                    .stdout(true)
                    .stderr(true),
            )
            .await
            .context("attaching to tool pod")?;

        let invocation_bytes = serde_json::to_vec(inv)?;
        if let Some(mut stdin) = attached.stdin() {
            stdin
                .write_all(&invocation_bytes)
                .await
                .context("writing invocation to tool stdin")?;
            // Dropping the handle closes the write half, signalling EOF —
            // the tool contract expects exactly one JSON object on stdin,
            // never a stream it has to know when to stop reading.
        }

        let mut stdout = String::new();
        if let Some(mut out) = attached.stdout() {
            out.read_to_string(&mut stdout).await.ok();
        }
        let mut stderr = String::new();
        if let Some(mut err) = attached.stderr() {
            err.read_to_string(&mut stderr).await.ok();
        }
        Ok((stdout, stderr))
    }

    async fn wait_for_exit_code(&self, pods: &Api<Pod>, pod_name: &str) -> anyhow::Result<i32> {
        loop {
            let pod = pods.get(pod_name).await?;
            if let Some(status) = pod.status {
                if let Some(container_statuses) = status.container_statuses {
                    if let Some(terminated) = container_statuses
                        .first()
                        .and_then(|cs| cs.state.as_ref())
                        .and_then(|s| s.terminated.as_ref())
                    {
                        return Ok(terminated.exit_code);
                    }
                }
            }
            sleep(POLL_INTERVAL).await;
        }
    }
}

#[async_trait]
impl JobRunner for K8sJobRunner {
    async fn run(
        &self,
        tool: &ToolManifestRow,
        inv: &ToolInvocation,
        principal: &PrincipalId,
    ) -> anyhow::Result<JobResult> {
        let overall = timeout(
            Duration::from_secs(tool.timeout_seconds as u64) + TIMEOUT_SLACK,
            self.attempt(tool, inv, principal),
        )
        .await;
        match overall {
            Ok(inner) => inner,
            Err(_) => Ok(JobResult::Timeout),
        }
    }
}

#[cfg(test)]
mod spec_tests {
    use super::*;
    use crate::jobs::ToolInvocation;
    use std::collections::BTreeMap;

    fn tool() -> ToolManifestRow {
        ToolManifestRow {
            name: "http_get".to_string(),
            image: "example.com/tool-http-get@sha256:1111111111111111111111111111111111111111111111111111111111111111".to_string(),
            description: "fetches a URL".to_string(),
            args_json_schema: serde_json::json!({}),
            credentials: vec!["web".to_string()],
            resources: serde_json::json!({}),
            timeout_seconds: 30,
            needs_workspace: false,
        }
    }

    fn invocation() -> ToolInvocation {
        ToolInvocation {
            tool: "http_get".to_string(),
            arguments: serde_json::json!({ "path": "/status" }),
            turn_id: "turn-00000001".to_string(),
            workspace: "/workspace".to_string(),
        }
    }

    fn as_json(job: &k8s_openapi::api::batch::v1::Job) -> serde_json::Value {
        serde_json::to_value(job).expect("Job must serialize")
    }

    #[test]
    fn no_service_account_token_is_mounted() {
        let mut envs = BTreeMap::new();
        envs.insert(
            "HTTP_GET_BASE_URL".to_string(),
            "http://broker/web".to_string(),
        );
        let job = build_job_spec(
            "kubeclaw",
            "job-1",
            &tool(),
            &invocation(),
            "job-1-token",
            &envs,
        )
        .expect("valid spec");
        let v = as_json(&job);
        let pod_spec = &v["spec"]["template"]["spec"];
        assert_eq!(
            pod_spec["automountServiceAccountToken"],
            serde_json::json!(false)
        );
    }

    #[test]
    fn the_pod_runs_non_root_with_a_read_only_root_filesystem() {
        let mut envs = BTreeMap::new();
        envs.insert(
            "HTTP_GET_BASE_URL".to_string(),
            "http://broker/web".to_string(),
        );
        let job = build_job_spec(
            "kubeclaw",
            "job-1",
            &tool(),
            &invocation(),
            "job-1-token",
            &envs,
        )
        .expect("valid spec");
        let v = as_json(&job);
        let pod_spec = &v["spec"]["template"]["spec"];
        assert_eq!(
            pod_spec["securityContext"]["runAsNonRoot"],
            serde_json::json!(true)
        );
        let container = &pod_spec["containers"][0];
        assert_eq!(
            container["securityContext"]["readOnlyRootFilesystem"],
            serde_json::json!(true)
        );
        assert_eq!(
            container["securityContext"]["allowPrivilegeEscalation"],
            serde_json::json!(false)
        );
    }

    #[test]
    fn fs_group_matches_run_as_user_so_the_non_root_container_can_read_the_secret_volume() {
        // Kubernetes Secret volumes are always root:root-owned; `fsGroup`
        // is the *only* way to make one group-readable by a non-root
        // container. Without it, a container running as `runAsUser: 65532`
        // matches neither the volume's owner nor its group, and reading
        // the mounted token fails with permission denied for every
        // credentialed tool — the same bug class the broker's own
        // signing-key mount hit and fixed (e2e/manifests/broker.yaml).
        let job = build_job_spec(
            "kubeclaw",
            "job-1",
            &tool(),
            &invocation(),
            "job-1-token",
            &BTreeMap::new(),
        )
        .expect("valid spec");
        let v = as_json(&job);
        let pod_spec = &v["spec"]["template"]["spec"];
        assert_eq!(
            pod_spec["securityContext"]["fsGroup"],
            serde_json::json!(65532)
        );
        assert_eq!(
            pod_spec["securityContext"]["fsGroup"], pod_spec["securityContext"]["runAsUser"],
            "fsGroup must match runAsUser or the container still can't read its own token"
        );
    }

    #[test]
    fn the_capability_token_is_mounted_as_a_read_only_file_at_the_fixed_path_not_an_env_var() {
        let mut envs = BTreeMap::new();
        envs.insert(
            "HTTP_GET_BASE_URL".to_string(),
            "http://broker/web".to_string(),
        );
        let job = build_job_spec(
            "kubeclaw",
            "job-1",
            &tool(),
            &invocation(),
            "job-1-token",
            &envs,
        )
        .expect("valid spec");
        let v = as_json(&job);
        let container = &v["spec"]["template"]["spec"]["containers"][0];

        let mounts = container["volumeMounts"].as_array().expect("volumeMounts");
        let token_mount = mounts
            .iter()
            .find(|m| m["mountPath"] == serde_json::json!(crate::jobs::TOOL_TOKEN_MOUNT_PATH))
            .expect("a volume mount at the fixed token path");
        assert_eq!(token_mount["readOnly"], serde_json::json!(true));

        let volumes = v["spec"]["template"]["spec"]["volumes"]
            .as_array()
            .expect("volumes");
        let token_volume_name = token_mount["name"].as_str().unwrap();
        let token_volume = volumes
            .iter()
            .find(|vol| vol["name"] == serde_json::json!(token_volume_name))
            .expect("the matching volume definition");
        assert_eq!(
            token_volume["secret"]["secretName"],
            serde_json::json!("job-1-token")
        );
        // 0440, not 0400: the mounted file is root:root-owned by
        // Kubernetes, and 65532 (the container's runAsUser) matches
        // neither "owner" nor "other" — only "group", via fsGroup (see
        // `fs_group_matches_run_as_user_...` above). 0400 would make the
        // token unreadable by the very container it's mounted for.
        assert_eq!(
            token_volume["secret"]["defaultMode"],
            serde_json::json!(0o440)
        );

        // Positive control: an env var carrying the token would also make
        // "mounted as a file" trivially true by accident if this assertion
        // only checked for the volume mount and never looked at env — rule
        // that out explicitly.
        let env = container["env"].as_array().cloned().unwrap_or_default();
        assert!(
            env.iter().all(|e| {
                e["name"] != serde_json::json!("KUBECLAW_TOKEN")
                    && !e["value"]
                        .as_str()
                        .map(|v| v.contains("token"))
                        .unwrap_or(false)
            }),
            "the token must never appear as a container env var"
        );
    }

    #[test]
    fn base_url_envs_from_the_catalog_are_set_and_nothing_else_is_forwarded() {
        let mut envs = BTreeMap::new();
        envs.insert(
            "HTTP_GET_BASE_URL".to_string(),
            "http://broker/web".to_string(),
        );
        let job = build_job_spec(
            "kubeclaw",
            "job-1",
            &tool(),
            &invocation(),
            "job-1-token",
            &envs,
        )
        .expect("valid spec");
        let v = as_json(&job);
        let container = &v["spec"]["template"]["spec"]["containers"][0];
        let env = container["env"].as_array().cloned().unwrap_or_default();
        assert_eq!(
            env.len(),
            1,
            "only the catalog-declared base-URL env var should be set"
        );
        assert_eq!(env[0]["name"], serde_json::json!("HTTP_GET_BASE_URL"));
        assert_eq!(env[0]["value"], serde_json::json!("http://broker/web"));
    }

    #[test]
    fn needs_workspace_true_mounts_an_emptydir_at_workspace() {
        let mut tool = tool();
        tool.needs_workspace = true;
        let job = build_job_spec(
            "kubeclaw",
            "job-1",
            &tool,
            &invocation(),
            "job-1-token",
            &BTreeMap::new(),
        )
        .expect("valid spec");
        let v = as_json(&job);
        let container = &v["spec"]["template"]["spec"]["containers"][0];
        let mounts = container["volumeMounts"].as_array().unwrap();
        assert!(mounts
            .iter()
            .any(|m| m["mountPath"] == serde_json::json!("/workspace")));
    }

    #[test]
    fn needs_workspace_false_mounts_no_workspace_volume() {
        let job = build_job_spec(
            "kubeclaw",
            "job-1",
            &tool(),
            &invocation(),
            "job-1-token",
            &BTreeMap::new(),
        )
        .expect("valid spec");
        let v = as_json(&job);
        let container = &v["spec"]["template"]["spec"]["containers"][0];
        let mounts = container["volumeMounts"].as_array().unwrap();
        assert!(!mounts
            .iter()
            .any(|m| m["mountPath"] == serde_json::json!("/workspace")));
    }

    #[test]
    fn the_pod_carries_the_workload_label_the_static_networkpolicy_actually_selects_on() {
        // Must match e2e/manifests/networkpolicy.yaml's podSelector exactly:
        //   podSelector:
        //     matchLabels:
        //       kubeclaw.io/workload: "true"
        // A pod matched by *no* NetworkPolicy has unrestricted egress in
        // Kubernetes — not blocked — so this label, not `kubeclaw.io/tier`,
        // is what actually puts a tool Job under any network restriction
        // at all. If either this label or that file's selector changes,
        // the other must change with it.
        let job = build_job_spec(
            "kubeclaw",
            "job-1",
            &tool(),
            &invocation(),
            "job-1-token",
            &BTreeMap::new(),
        )
        .expect("valid spec");
        let v = as_json(&job);
        let labels = v["spec"]["template"]["metadata"]["labels"].clone();
        assert_eq!(labels["kubeclaw.io/workload"], serde_json::json!("true"));
    }

    #[test]
    fn the_job_also_carries_the_t3_tier_and_tool_labels_for_observability() {
        // Not selected on by any NetworkPolicy (see the workload-label test
        // above for the one that is) — these two exist so an operator can
        // find "every T3 pod" or "every pod running tool X" without
        // depending on the security-relevant label.
        let job = build_job_spec(
            "kubeclaw",
            "job-1",
            &tool(),
            &invocation(),
            "job-1-token",
            &BTreeMap::new(),
        )
        .expect("valid spec");
        let v = as_json(&job);
        let labels = v["spec"]["template"]["metadata"]["labels"].clone();
        assert_eq!(labels["kubeclaw.io/tier"], serde_json::json!("t3"));
        assert_eq!(labels["kubeclaw.io/tool"], serde_json::json!("http_get"));
    }

    #[test]
    fn the_pod_never_restarts_and_the_job_never_auto_retries() {
        // Retries are the runner's decision (JobResult::Error is definitive,
        // never a silently-retried call — same rule as the LLM side, Task
        // 3), not Kubernetes'.
        let job = build_job_spec(
            "kubeclaw",
            "job-1",
            &tool(),
            &invocation(),
            "job-1-token",
            &BTreeMap::new(),
        )
        .expect("valid spec");
        let v = as_json(&job);
        assert_eq!(
            v["spec"]["template"]["spec"]["restartPolicy"],
            serde_json::json!("Never")
        );
        assert_eq!(v["spec"]["backoffLimit"], serde_json::json!(0));
    }

    #[test]
    fn active_deadline_matches_the_tools_declared_timeout() {
        let job = build_job_spec(
            "kubeclaw",
            "job-1",
            &tool(),
            &invocation(),
            "job-1-token",
            &BTreeMap::new(),
        )
        .expect("valid spec");
        let v = as_json(&job);
        assert_eq!(v["spec"]["activeDeadlineSeconds"], serde_json::json!(30));
    }

    #[test]
    fn two_parallel_calls_to_the_same_tool_in_the_same_turn_get_different_job_names() {
        // The concurrency model runs a model's parallel tool-call batch
        // concurrently (Task 4's "Interfaces" note) — two `http_get` calls
        // in one turn are routine, not an edge case. A name derived from
        // `tool.name` + `turn_id` alone (ignoring the per-attempt `job_id`)
        // is identical for both, so the second `jobs.create()` would fail
        // `AlreadyExists` and silently break one of the two calls.
        let job_a = build_job_spec(
            "kubeclaw",
            "job-aaaaaaaa-1111-1111-1111-111111111111",
            &tool(),
            &invocation(),
            "job-1-token",
            &BTreeMap::new(),
        )
        .expect("valid spec");
        let job_b = build_job_spec(
            "kubeclaw",
            "job-bbbbbbbb-2222-2222-2222-222222222222",
            &tool(),
            &invocation(),
            "job-1-token",
            &BTreeMap::new(),
        )
        .expect("valid spec");
        assert_ne!(
            job_a.metadata.name, job_b.metadata.name,
            "two Jobs for the same tool and turn but different job_ids must not collide"
        );
    }

    #[test]
    fn a_long_tool_name_still_produces_distinct_valid_job_names_for_different_job_ids() {
        // `manifest-tool.schema.json`'s tool-name pattern (`^[a-z0-9_]+$`)
        // has no `maxLength`, so a long tool name is accepted by the
        // registry today. A tail-truncating job_name() cuts whatever's
        // appended last first — here, job_part, the one thing that
        // distinguishes two parallel calls — once "kubeclaw-tool-" (14
        // chars) plus the tool name alone reaches the 63-char limit, i.e.
        // a tool name of ~49 characters or more. This tool name is well
        // past that threshold specifically to pin the case that regressed.
        let mut long_named_tool = tool();
        long_named_tool.name = "a".repeat(55);

        let job_a = build_job_spec(
            "kubeclaw",
            "job-aaaaaaaa-1111-1111-1111-111111111111",
            &long_named_tool,
            &invocation(),
            "job-1-token",
            &BTreeMap::new(),
        )
        .expect("valid spec");
        let job_b = build_job_spec(
            "kubeclaw",
            "job-bbbbbbbb-2222-2222-2222-222222222222",
            &long_named_tool,
            &invocation(),
            "job-1-token",
            &BTreeMap::new(),
        )
        .expect("valid spec");

        let name_a = job_a.metadata.name.expect("job_a must have a name");
        let name_b = job_b.metadata.name.expect("job_b must have a name");
        assert_ne!(
            name_a, name_b,
            "a long tool name must not truncate away the job_id suffix that keeps parallel calls unique"
        );

        // Positive control: both names must still be valid Kubernetes
        // object names, not just "different from each other" — an empty
        // string and a one-character string are also "different".
        for name in [&name_a, &name_b] {
            assert!(
                name.len() <= 63,
                "job name {name:?} exceeds the 63-char DNS-1123 limit"
            );
            assert!(
                name.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
                "job name {name:?} contains characters outside [a-z0-9-]"
            );
            assert!(
                name.chars().next().unwrap().is_ascii_alphanumeric()
                    && name.chars().last().unwrap().is_ascii_alphanumeric(),
                "job name {name:?} must start and end with an alphanumeric character"
            );
        }
    }
}

#[cfg(test)]
mod completion_tests {
    use super::*;
    use crate::jobs::JobResult;

    #[test]
    fn a_zero_exit_with_valid_json_stdout_is_ok() {
        let result = interpret_completion(0, "{\"content\":[],\"isError\":false}", "");
        assert_eq!(
            result,
            JobResult::Ok(serde_json::json!({"content": [], "isError": false}))
        );
    }

    #[test]
    fn a_zero_exit_with_non_json_stdout_is_still_an_error_carrying_the_stderr_tail() {
        // A well-behaved exit code does not excuse garbage output (spec §6.2,
        // pinned by `conformance/tool`'s identical rule).
        let result = interpret_completion(0, "not json at all", "panic: something broke");
        assert_eq!(
            result,
            JobResult::Error {
                exit_code: 0,
                stderr_tail: "panic: something broke".to_string()
            }
        );
    }

    #[test]
    fn a_nonzero_exit_is_an_error_regardless_of_stdout_content() {
        let result = interpret_completion(1, "{\"content\":[],\"isError\":false}", "oops");
        assert_eq!(
            result,
            JobResult::Error {
                exit_code: 1,
                stderr_tail: "oops".to_string()
            }
        );
    }

    #[test]
    fn stderr_is_truncated_to_its_tail_not_returned_in_full() {
        let long_stderr = (1..=100)
            .map(|n| format!("line{n}"))
            .collect::<Vec<_>>()
            .join("\n");
        let result = interpret_completion(1, "", &long_stderr);
        match result {
            JobResult::Error { stderr_tail, .. } => {
                assert!(
                    !stderr_tail.contains("line1\n"),
                    "the tail must not include early lines"
                );
                assert!(
                    stderr_tail.contains("line100"),
                    "the tail must include the last line"
                );
            }
            other => panic!("expected Error, got {other:?}"),
        }
    }
}
