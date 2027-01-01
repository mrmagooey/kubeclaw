//! Foreground tool Jobs: the stdin document, the attach+feed step and per-attempt run/wait/read/reap.

use super::*;
use super::pod_record::owned_pods;

/// A11: bounds the attach+feed step for the workspace init container
/// specifically, independent of the per-attempt outer timeout -- a
/// hang here (as opposed to Kubernetes simply never scheduling the
/// pod, still bounded only by the outer timeout, unchanged) gets its
/// own clearly-attributable failure rather than silently consuming the
/// whole attempt's budget.
pub(super) const WORKSPACE_FEED_TIMEOUT: Duration = Duration::from_secs(30);

/// The document the tool container reads on stdin: the executor spec for a command-template tool, the invocation otherwise.
pub(super) fn stdin_document(tool: &ToolManifestRow, inv: &ToolInvocation) -> anyhow::Result<Vec<u8>> {
    match (&tool.exec, &inv.exec_spec) {
        (Some(_), Some(spec)) => Ok(serde_json::to_vec(spec)?),
        (Some(_), None) => anyhow::bail!("a command-template tool was dispatched without its executor spec"),
        (None, _) if tool.sandbox.is_some() => anyhow::bail!("a sandbox row without its executor marker cannot be fed"),
        (None, _) => Ok(serde_json::to_vec(inv)?),
    }
}

/// Guarantees the Job's registry row is ended and the Job and its token Secret are reaped no matter how
/// `attempt()` exits — success, an early `?` (a catalog mismatch, a bad
/// spec), an early `Ok(tool_job_failed(..))` return (Task 1: a failed
/// `create`), or the pod's whole future being dropped
/// mid-flight when `run()`'s outer `timeout` elapses. A plain "reap at the
/// end of the function" sequence only runs on the paths that reach it: an
/// early return skips it, and a future that is cancelled by `tokio::time::
/// timeout` is dropped without running anything sequenced after its next
/// await point, so nothing "at the end" ever executes at all. `Drop` runs
/// on every one of those paths, so it's the only place this can live.
/// `Drop::drop` can't `.await`, so it hands the work to a detached task.
/// The task ends the Job's registry row FIRST (three attempts, one second
/// apart; a row that stays live is ended by the leader sweep), so the
/// Job's token stops working before the pod goes away, and then deletes
/// the Job and the Secret, best-effort and unconditional rather than
/// happy-path-only. Architecture spec §7.2 requires a timed-out attempt to
/// end in "Job reaped"; this is what makes that true.
pub(super) struct JobCleanupGuard {
    jobs: Api<K8sJob>,
    secrets: Api<Secret>,
    job_name: Option<String>,
    /// `None` for a Job with no token Secret (a `network: none` sandbox).
    secret_name: Option<String>,
    /// V7: a Job with a managed mount is deleted with Foreground propagation (the Job object stays until its pods are gone, so
    /// "Job 404" in the release barrier means the pods are gone); never a Background delete for these.
    foreground: bool,
    /// The registry and the Job's id when the Job carries a token: its row is ended before the Job is deleted.
    registry: Option<(std::sync::Arc<dyn JobRegistry>, uuid::Uuid)>,
}

impl Drop for JobCleanupGuard {
    fn drop(&mut self) {
        let reap_params = DeleteParams {
            propagation_policy: Some(PropagationPolicy::Background),
            ..DeleteParams::default()
        };
        let job_params = if self.foreground { foreground_delete_params() } else { reap_params.clone() };
        let jobs = self.jobs.clone();
        let secrets = self.secrets.clone();
        let job_name = self.job_name.take();
        let secret_name = self.secret_name.take();
        let registry = self.registry.take();
        tokio::spawn(async move {
            if let Some((registry, job)) = registry {
                end_row_with_retries(registry.as_ref(), job).await;
            }
            if let Some(job_name) = job_name {
                let _ = jobs.delete(&job_name, &job_params).await;
            }
            if let Some(secret_name) = secret_name {
                let _ = secrets.delete(&secret_name, &reap_params).await;
            }
        });
    }
}

/// Attempts to end a Job's registry row, and the pause between them.
const END_ATTEMPTS: u32 = 3;
const END_RETRY_PAUSE: Duration = Duration::from_secs(1);

/// Ends the row, retrying a failed write; after the last failure the sweep is left to end it.
pub(super) async fn end_row_with_retries(registry: &dyn JobRegistry, job: uuid::Uuid) {
    for attempt in 1..=END_ATTEMPTS {
        match registry.end(job).await {
            Ok(()) => return,
            Err(e) => tracing::debug!(job = %job, attempt, error = ?e, "ending a job's registry row failed"),
        }
        if attempt < END_ATTEMPTS {
            sleep(END_RETRY_PAUSE).await;
        }
    }
    tracing::warn!(job = %job, "ending a job's registry row failed after 3 attempts; the sweep ends it");
}

/// Upper bound on awaiting the attach websocket task after stdin is closed (see `attach_and_feed_stdin`).
const STDIN_DELIVERY_TIMEOUT: Duration = Duration::from_secs(30);

impl K8sJobRunner {
    #[cfg(test)]
    pub(super) async fn attempt(
        &self,
        tool: &ToolManifestRow,
        inv: &ToolInvocation,
        principal: &PrincipalId,
        attachments: &[WorkspaceAttachment],
        delegation: Option<&str>,
        identity: Option<&str>,
    ) -> anyhow::Result<JobResult> {
        self.attempt_with(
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

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn attempt_with(
        &self,
        tool: &ToolManifestRow,
        inv: &ToolInvocation,
        principal: &PrincipalId,
        attachments: &[WorkspaceAttachment],
        delegation: Option<&str>,
        identity: Option<&str>,
        services: &ServiceGrant,
    ) -> anyhow::Result<JobResult> {
        let job_uuid = inv.job_id.unwrap_or_else(uuid::Uuid::new_v4);
        let job_id = job_uuid.to_string();
        let secret_name = format!("kubeclaw-tool-token-{job_id}");
        let managed = inv.mounts.iter().any(|m| m.volume_id.is_some());
        // Fix round 1 (R-G1-2): computed early and independently of
        // `build_job_spec` below, which recomputes the IDENTICAL value
        // from the same three inputs (`job_name` is pure/deterministic) --
        // purely so every `tool_job_failed` call site in this function has
        // a job identifier to log, including the two new ones below that
        // can fire before `build_job_spec` ever runs. `build_job_spec`'s
        // own `job_spec.metadata.name` extraction further down is
        // unchanged and remains the authoritative value actually sent to
        // the apiserver.
        let job_name_for_log = job_name(&tool.name, &inv.turn_id, &job_id);

        // Every config-only failure (catalog resolution, env collisions) is decided
        // BEFORE anything is created: a refusal here never leaves a token Secret.
        // Fix round 1 (R-G1-2 #1): a credential naming no matching catalog
        // entry is a per-tool catalog-consistency bug (an operator error --
        // see this function's own doc comment above) -- NOT an
        // authorization decision like `credential_ids`'s tunnel-destination
        // gate above it, which refuses minting a token at all. Nothing is
        // being refused here, just a dangling reference resolved. This is
        // the exact failure mode `docs/PROJECT-STATE.md` records (an e2e
        // fixture with an empty `credential_id` making dispatch fail with
        // "no catalog entry") -- before this fix, that killed the whole
        // turn instead of just this one tool call.
        if let Err(e) = crate::jobs::check_sandbox_row(tool, services) {
            return Ok(sandbox_refused(&job_name_for_log, tool, inv, e, crate::jobs::SANDBOX_REFUSED));
        }
        // The runner enforces readiness itself (the turn layer's check is the first lock, this is the second).
        if sandbox_no_network(tool) && !self.sandbox_network_ready().await {
            tracing::error!(tool = %tool.name, "sandbox network policy missing; refusing a network: none sandbox Job");
            return Ok(sandbox_refused(&job_name_for_log, tool, inv, anyhow::anyhow!("the sandbox network policy is not ready"), crate::jobs::SANDBOX_POLICY_MISSING));
        }
        // A token-bearing Job needs the id its registration used; with none, no token is minted and nothing is created.
        let no_token = sandbox_no_network(tool);
        if let Some(e) = self.token_job_refusal(no_token, inv.job_id) {
            return Ok(tool_job_failed(&job_name_for_log, tool, inv, e));
        }
        let base_url_envs = match self.resolved_envs(tool, services) {
            Ok(envs) => envs,
            Err(e) => return Ok(tool_job_failed(&job_name_for_log, tool, inv, e)),
        };
        // Ensures the task's network policies before any Secret or Job exists; a refusal here starts nothing.
        let profiles = self.egress.snapshot();
        let egress = match self.egress_for_scope(&profiles, tool, &inv.scope, inv.egress_admitted.as_ref()).await {
            Ok(c) => c,
            Err(r) => return Ok(egress_refusal_result(&job_name_for_log, tool, inv, r)),
        };

        // Mint naming exactly the manifest's declared credentials (Step 2's
        // security property) and stage it as a Secret — the volume
        // `build_job_spec` mounts read-only at the fixed token path.
        // A `network: none` sandbox mints nothing and creates no Secret; whatever credentials, delegation or identity the
        // caller passed are ignored.
        let (delegation, identity) = if no_token { (None, None) } else { (delegation, identity) };
        let creds: Vec<CredentialId> = if no_token {
            Vec::new()
        } else {
            credential_ids_skipping(tool, &self.catalog, &services.service_ids)
                .context("resolving tool credentials against the catalog")?
        };
        let token = if no_token {
            None
        } else {
            Some(self.keyring.mint_job_with_services(
                job_uuid,
                &principal.0.to_string(),
                &creds,
                &token_pri(principal, services),
                &services.descriptors,
                Duration::from_secs(tool.timeout_seconds as u64 + TIMEOUT_SLACK.as_secs()),
                &inv.scope,
            )?)
        };

        let secrets: Api<Secret> = Api::namespaced(self.client.clone(), &self.namespace);
        let jobs: Api<K8sJob> = Api::namespaced(self.client.clone(), &self.namespace);
        let total_bytes: u64 = attachments.iter().map(|a| a.bytes.len() as u64).sum();
        let job_spec = build_job_spec_with(
            &self.namespace,
            &job_id,
            tool,
            inv,
            &secret_name,
            &base_url_envs,
            &self.dns_ip,
            &self.workspace_init_image,
            // C1: always Some -- the workspace is bounded by attachments + 1 MiB even with no attachments.
            WorkspaceSizing::Sized { bytes: total_bytes, unpack: !attachments.is_empty() },
            delegation.is_some(),
            identity.is_some(),
            None,
            self.scratch_max_mib,
            self.shm_max_mib,
            proxy_for(&self.broker_proxy, &creds, &self.catalog),
            egress,
        )?;
        // Logged at spawn decision, before the Job is created.
        if let Some(p) = egress.profile() {
            tracing::info!("{}", crate::egress::spawn_line(&p.name, &tool.name, &tool.image, &job_name_for_log));
        }
        let job_name = job_spec
            .metadata
            .name
            .clone()
            .context("Job spec had no name")?;

        // Fix round 1 (R-G1-2 #2) / C1: the guard is armed with the deterministic Job name BEFORE the Job `create`, so
        // an ambiguous outcome (the client sees the create fail but the apiserver processed it) still ends in a
        // delete. Harmless when nothing was created: deleting a name that was never created is a 404, discarded like
        // every other best-effort reap here. From here on, every exit path -- an early `?`/`Ok(tool_job_failed(..))`,
        // a normal return, or this whole future being dropped when `run()`'s outer timeout elapses -- reaps whatever
        // was actually created; `JobCleanupGuard::drop` is the only place that runs on all of those.
        // The Secret is NOT armed yet: a Job-create 409 (a reused `job_id`) must never delete an earlier call's Secret.
        // V7: a managed-mount Job is deleted with Foreground propagation (`foreground`), never Background.
        let mut guard = JobCleanupGuard {
            jobs: jobs.clone(),
            secrets: secrets.clone(),
            job_name: Some(job_name.clone()),
            secret_name: None,
            foreground: managed,
            registry: self.job_registry.clone().filter(|_| token.is_some()).map(|r| (r, job_uuid)),
        };
        // Task 1: every failure from here on is ordinary Kubernetes orchestration mechanics with no real exit code to
        // report -- fails only this tool call (`tool_job_failed`), never the whole turn.
        let created = match jobs
            .create(&PostParams::default(), &job_spec)
            .await
            .context("creating tool Job")
        {
            Ok(j) => j,
            Err(e) => {
                if is_conflict(&e) {
                    // A live Job of that name belongs to an earlier call (a reused `job_id`): never delete it.
                    guard.job_name = None;
                    guard.registry = None;
                }
                return Ok(tool_job_failed(&job_name, tool, inv, e));
            }
        };

        // The pods this call feeds and observes are the ones this Job (by uid) controls.
        let job_uid = match created.metadata.uid.clone() {
            Some(u) => u,
            None => return Ok(tool_job_failed(&job_name, tool, inv, anyhow::anyhow!("the created Job has no uid"))),
        };
        // C1: the Job FIRST, so the Secret can name it as its owner (the TTL controller then reaps both). The pod waits
        // in ContainerCreating (the kubelet retries the required Secret mount) until the Secret exists. A coordinator
        // crash between the two creates is bounded by the Job's activeDeadlineSeconds and the TTL.
        if let Some(token) = &token {
            let string_data = secret_string_data(token, delegation, identity);
            // Armed before the create, for the same ambiguity reason as the Job above.
            guard.secret_name = Some(secret_name.clone());
            let secret: Secret = match job_owned_secret_json(&self.namespace, &secret_name, &created, string_data)
                .and_then(|j| serde_json::from_value(j).map_err(Into::into))
            {
                Ok(s) => s,
                Err(e) => return Ok(tool_job_failed(&job_name, tool, inv, e)),
            };
            if let Err(e) = secrets
                .create(&PostParams::default(), &secret)
                .await
                .context("creating capability token Secret")
            {
                if is_conflict(&e) {
                    // That Secret is not ours (a reused `job_id`); our own Job is still deleted by the guard.
                    guard.secret_name = None;
                }
                return Ok(tool_job_failed(&job_name, tool, inv, e));
            }
        }

        // The pod's address is recorded before anything is fed to it (a tokenless sandbox has no registry row).
        if token.is_some() {
            let pods: Api<Pod> = Api::namespaced(self.client.clone(), &self.namespace);
            if let Err(e) = self.record_pod_address(&pods, &job_name, &job_uid, job_uuid).await {
                return Ok(tool_job_failed(&job_name, tool, inv, e));
            }
        }
        self.run_and_collect(&job_name, &job_uid, tool, inv, attachments)
            .await
    }

    /// Waits for the Job's pod to exist and start, attaches to feed it the
    /// invocation JSON on stdin (mirroring `conformance/tool`'s Docker-pipe
    /// approach over the real cluster attach API instead), waits for the
    /// container to actually terminate so its exit code is available, then
    /// reads its output back via `pods/log`. The whole sequence runs under
    /// `run()`'s single outer timeout — a pod that never leaves `Pending`
    /// (no node, image pull stuck) times out exactly the same way a
    /// started-but-hung tool process does.
    pub(super) async fn run_and_collect(
        &self,
        job_name: &str,
        job_uid: &str,
        tool: &ToolManifestRow,
        inv: &ToolInvocation,
        attachments: &[WorkspaceAttachment],
    ) -> anyhow::Result<JobResult> {
        let pods: Api<Pod> = Api::namespaced(self.client.clone(), &self.namespace);

        if !attachments.is_empty() {
            if let Some(failure) = self
                .feed_workspace(&pods, job_name, job_uid, tool, inv, attachments)
                .await
            {
                return Ok(failure);
            }
        }

        // Task 1: `wait_for_pod` itself erroring (an apiserver list/watch
        // failure) is the main container's own analog of
        // `wait_for_init_container` erroring in `feed_workspace` above --
        // fails only this tool call, same as that one, instead of a bare
        // `?` ending the whole turn.
        let pod_name = match self.wait_for_pod(&pods, job_name, job_uid).await {
            Ok(PodWait::Running(name)) => name,
            Ok(PodWait::InstallFailed(reason)) => return Ok(install_failed(job_name, tool, inv, &reason)),
            // Final-review finding 1: the init container was already fed
            // successfully (we're past `feed_workspace`'s own return) but
            // then exited non-zero before the main container ever
            // started -- fail fast with its real exit code/log instead
            // of letting the main-container wait below poll out the full
            // outer timeout with nothing to match.
            Ok(PodWait::InitFailedAfterFeed {
                pod_name,
                exit_code,
                reason,
            }) => {
                let log = self
                    .fetch_container_log(&pods, &pod_name, super::WORKSPACE_INIT_CONTAINER_NAME)
                    .await;
                tracing::error!(
                    job = %job_name,
                    tool = %tool.name,
                    turn_id = %inv.turn_id,
                    exit_code,
                    reason = ?reason,
                    "workspace init container exited non-zero after a successful feed"
                );
                return Ok(interpret_completion(
                    exit_code,
                    reason.as_deref(),
                    &log,
                    &log,
                ));
            }
            Err(e) => return Ok(tool_job_failed(job_name, tool, inv, e)),
        };
        // Task 1: both the invocation JSON's own (de facto infallible,
        // but typed fallible) serialization and the attach/stdin-write to
        // the MAIN container -- the direct analog of `feed_workspace`'s
        // own `attach_and_feed_stdin` call for the init container --
        // fail only this tool call rather than ending the turn.
        let payload = match stdin_document(tool, inv) {
            Ok(p) => p,
            Err(e) => return Ok(tool_job_failed(job_name, tool, inv, e)),
        };
        if let Err(e) = self
            .attach_and_feed_stdin(&pods, &pod_name, super::TOOL_CONTAINER_NAME, &payload)
            .await
        {
            return Ok(tool_job_failed(job_name, tool, inv, e));
        }
        // Task 1: polling for the main container's exit code is an
        // apiserver `get` call like any other here -- an error fails
        // only this tool call too.
        let mut exit = match self.wait_for_exit_code(&pods, &pod_name).await {
            Ok(v) => v,
            Err(e) => return Ok(tool_job_failed(job_name, tool, inv, e)),
        };
        // An exit-0 evicted pod is `Succeeded` with no reason: only the kubelet's Event records the eviction.
        if matches!(exit, PodExit::Exited { .. }) {
            let event = self.eviction_event(&pod_name).await;
            exit = with_eviction_event(exit, event);
        }
        if let PodExit::Evicted { message, .. } = &exit {
            tracing::warn!(
                job = %job_name,
                tool = %tool.name,
                turn_id = %inv.turn_id,
                message = %message,
                "the tool's pod was evicted by the kubelet (scratch overrun or node pressure)"
            );
        }
        // A failed or oversized log read fails only this tool call (never a bare `?`); an eviction keeps its message.
        match foreground_result(exit, self.read_output(&pods, &pod_name).await, self.tool_output_max_bytes) {
            Ok(r) => Ok(r),
            Err(e) => Ok(tool_job_failed(job_name, tool, inv, e)),
        }
    }

    /// R-TA4 (fix round 1): pushes this call's attachments into the
    /// workspace init container. Returns `None` on success (continue to
    /// the main container above, unchanged); `Some(JobResult::Error)` on
    /// ANY workspace-prep failure -- `wait_for_init_container` itself
    /// erroring (a "waiting" error, e.g. the apiserver list call
    /// failing), `WORKSPACE_FEED_TIMEOUT` elapsing, or
    /// `attach_and_feed_stdin` erroring outright.
    ///
    /// Before this fix, the timeout/feed-error path propagated via a
    /// bare `?`/`??`, which `run_and_collect`'s caller chain
    /// (`attempt` -> `run()` -> `execute_call`'s own `?`) turned
    /// into a TURN-ending error -- directly against A6's "fails that
    /// tool call" requirement. Returning `Ok(failure)` here instead
    /// means the caller never sees an `Err` for this step at all: the
    /// turn loop treats it as an ordinary tool result, exactly as A6
    /// requires, and unlike the pre-existing main-container
    /// attach/timeout path below `feed_workspace`'s call site
    /// (deliberately left unchanged -- a `?` there still ends the whole
    /// turn, same as before this fix). The Job is still reaped
    /// regardless of which branch returns, since `JobCleanupGuard`
    /// (`attempt`, `Drop`-based) doesn't care how `run_and_collect`
    /// resolves.
    ///
    /// The init container reaching `Terminated` is handled inline here,
    /// unchanged from before this fix: it already returns its own
    /// `JobResult::Error` (the real exit code and log tail, via
    /// `interpret_completion`) without ever propagating a bare `?`, so it
    /// already satisfied this same "fail only this call" property --
    /// this fix only had to catch the paths that didn't.
    pub(super) async fn feed_workspace(
        &self,
        pods: &Api<Pod>,
        job_name: &str,
        job_uid: &str,
        tool: &ToolManifestRow,
        inv: &ToolInvocation,
        attachments: &[WorkspaceAttachment],
    ) -> Option<JobResult> {
        let init_wait = match self.wait_for_init_container(pods, job_name, job_uid).await {
            Ok(w) => w,
            Err(e) => return Some(workspace_failed(job_name, tool, inv, e)),
        };
        let pod_name = match init_wait {
            InitWait::Terminated {
                pod_name,
                exit_code,
                reason,
            } => {
                let log = self
                    .fetch_container_log(pods, &pod_name, super::WORKSPACE_INIT_CONTAINER_NAME)
                    .await;
                tracing::error!(
                    job = %job_name,
                    tool = %tool.name,
                    turn_id = %inv.turn_id,
                    exit_code,
                    reason = ?reason,
                    "workspace init container terminated before it ever ran"
                );
                return Some(interpret_completion(
                    exit_code,
                    reason.as_deref(),
                    &log,
                    &log,
                ));
            }
            InitWait::Running(pod_name) => pod_name,
            InitWait::InstallFailed(reason) => return Some(install_failed(job_name, tool, inv, &reason)),
        };

        // Task 2 (gap/followups-g1b): borrows straight from `attachments`
        // -- no byte clone. `encode_frames` takes `&[(&str, &str, &[u8])]`
        // precisely so this collect only copies pointers/lengths, never
        // attachment bytes (which `encode_frames` itself still has to copy
        // exactly once, into its own output buffer).
        let payload = crate::workspace_frame::encode_frames(
            &attachments
                .iter()
                .map(|a| (a.sha256.as_str(), a.mime.as_str(), a.bytes.as_slice()))
                .collect::<Vec<_>>(),
        );
        let feed_err = match timeout(
            WORKSPACE_FEED_TIMEOUT,
            self.attach_and_feed_stdin(
                pods,
                &pod_name,
                super::WORKSPACE_INIT_CONTAINER_NAME,
                &payload,
            ),
        )
        .await
        {
            Ok(Ok(())) => None,
            Ok(Err(e)) => Some(e),
            Err(_elapsed) => Some(anyhow::anyhow!(
                "feeding the workspace init container timed out after {WORKSPACE_FEED_TIMEOUT:?}"
            )),
        };
        if let Some(e) = feed_err {
            return Some(workspace_failed(job_name, tool, inv, e));
        }

        // A8: one line per successful materialisation -- job, tool,
        // turn, count, total bytes, sha256 list (never content).
        tracing::info!(
            job = %job_name,
            tool = %tool.name,
            turn_id = %inv.turn_id,
            count = attachments.len(),
            total_bytes = attachments.iter().map(|a| a.bytes.len()).sum::<usize>(),
            shas = ?attachments.iter().map(|a| a.sha256.clone()).collect::<Vec<_>>(),
            "materialized attachments into tool workspace"
        );
        None
    }

    /// Polls until `WORKSPACE_INIT_CONTAINER_NAME` is either Running
    /// (ready to attach-and-feed) or Terminated (A11/r2 concern 1: a
    /// bad image digest, a `CreateContainerConfigError`, or the binary
    /// crashing on startup -- fails fast here rather than leaving the
    /// outer `wait_for_pod`/outer-timeout path to eventually time the
    /// whole attempt out with no diagnosable reason).
    pub(super) async fn wait_for_init_container(
        &self,
        pods: &Api<Pod>,
        job_name: &str,
        job_uid: &str,
    ) -> anyhow::Result<InitWait> {
        loop {
            let list = pods
                .list(&kube::api::ListParams::default().labels(&format!("job-name={job_name}")))
                .await?;
            if let Some(pod) = owned_pods(list.items, job_name, job_uid).into_iter().next() {
                let pod_name = pod.metadata.name.clone();
                if let Some(reason) = install_failure(&pod) {
                    return Ok(InitWait::InstallFailed(reason));
                }
                if let Some((exit_code, reason)) =
                    init_container_terminated(&pod, super::WORKSPACE_INIT_CONTAINER_NAME)
                {
                    return Ok(InitWait::Terminated {
                        pod_name: pod_name.context("pod had no name")?,
                        exit_code,
                        reason,
                    });
                }
                if init_container_running(&pod, super::WORKSPACE_INIT_CONTAINER_NAME) {
                    return Ok(InitWait::Running(pod_name.context("pod had no name")?));
                }
            }
            sleep(POLL_INTERVAL).await;
        }
    }

    /// `pods/log` scoped to one named container -- a failed init
    /// container needs ITS OWN log, not whatever `LogParams::default()`
    /// happens to pick once two containers exist (`read_output` names
    /// the tool container and caps the read).
    pub(super) async fn fetch_container_log(
        &self,
        pods: &Api<Pod>,
        pod_name: &str,
        container: &str,
    ) -> String {
        pods.logs(
            pod_name,
            &LogParams {
                container: Some(container.to_string()),
                ..LogParams::default()
            },
        )
        .await
        .unwrap_or_default()
    }

    /// Polls until the main "tool" container reaches `Running`, OR
    /// (final-review finding 1) the workspace init container is observed
    /// `Terminated` with a non-zero exit AFTER a successful feed --
    /// see `classify_pod_wait`, which this loop delegates every decision
    /// to, and `PodWait`'s own doc comment for why the second case needs
    /// catching here at all.
    pub(super) async fn wait_for_pod(&self, pods: &Api<Pod>, job_name: &str, job_uid: &str) -> anyhow::Result<PodWait> {
        loop {
            let list = pods
                .list(&kube::api::ListParams::default().labels(&format!("job-name={job_name}")))
                .await?;
            if let Some(pod) = owned_pods(list.items, job_name, job_uid).into_iter().next() {
                if let Some(outcome) =
                    classify_pod_wait(&pod, super::WORKSPACE_INIT_CONTAINER_NAME)?
                {
                    return Ok(outcome);
                }
            }
            sleep(POLL_INTERVAL).await;
        }
    }

    /// Feeds `bytes` to `container`'s stdin over `Api::attach` and waits until the stream has sent them all -- the
    /// only Kubernetes primitive that can write to a running
    /// container's stdin at all. `container` is explicit (A11): kube-rs
    /// (`AttachParams.container`) only auto-resolves when there is
    /// exactly ONE entry in `pod.spec.containers` -- it never looks at
    /// `initContainers` -- so a pod now carrying both the main "tool"
    /// container and (when attachments exist) the init container needs
    /// this named explicitly for either. Does not read the attach
    /// stream's own stdout/stderr back; see `read_output`'s doc
    /// comment for why.
    pub(super) async fn attach_and_feed_stdin(
        &self,
        pods: &Api<Pod>,
        pod_name: &str,
        container: &str,
        bytes: &[u8],
    ) -> anyhow::Result<()> {
        let mut attached = pods
            .attach(
                pod_name,
                &AttachParams::default().container(container).stdin(true),
            )
            .await
            .with_context(|| format!("attaching to container '{container}'"))?;

        let mut stdin = attached
            .stdin()
            .with_context(|| format!("no stdin writer for container '{container}'"))?;
        stdin
            .write_all(bytes)
            .await
            .with_context(|| format!("writing to container '{container}' stdin"))?;
        // `write_all` returning means the bytes are BUFFERED (kube pipes stdin through a 1 KiB in-memory duplex
        // into a websocket task), not DELIVERED. Shutting the writer sends EOF to that task, which flushes the
        // remaining frames and then sends the websocket close; the tool contract expects exactly one JSON
        // object on stdin, so EOF is also the end-of-input signal.
        stdin
            .shutdown()
            .await
            .with_context(|| format!("closing container '{container}' stdin"))?;
        drop(stdin);
        // Without awaiting the task, an attach stream that dies mid-delivery (an apiserver restart) leaves the
        // tool a truncated invocation and this call reports success. The task ends right after sending the
        // close frame, so on success this returns promptly; a stream error surfaces here as `Err`.
        // Residual: v4 attach has no kubelet ack, so a death AFTER the close frame is sent is undetectable.
        match timeout(STDIN_DELIVERY_TIMEOUT, attached.join()).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(anyhow::Error::new(e).context(format!(
                "delivering stdin to container '{container}': the attach stream ended before all of the input was sent"
            ))),
            Err(_) => anyhow::bail!(
                "delivering stdin to container '{container}': the attach stream did not finish sending within {}s",
                STDIN_DELIVERY_TIMEOUT.as_secs()
            ),
        }
    }

    /// Reads the tool's output back via `pods/log` (Task 10 fix, found by
    /// actually running this against a live cluster) instead of draining
    /// the attach stream's own stdout/stderr handles the way this function
    /// originally did: `tool-http-get` is a single HTTP round trip, fast
    /// enough that the container can write its output and exit before
    /// `Api::attach`'s websocket handshake even finishes — at which point
    /// there is no "live" stream left for that connection to capture, and
    /// every invocation silently came back as an empty result.
    /// `e2e/tests/egress.rs`'s own `job_logs` already reads output this
    /// same way, for the same reason (its `feed_stdin` discards the attach
    /// stream's stdout/stderr entirely). `pods/log` has no separate
    /// stdout/stderr channels — the container runtime interleaves them
    /// into one log — so `run_and_collect` passes this same text as both
    /// of `interpret_completion`'s parameters: the JSON result the tool
    /// contract requires on success, or its diagnostic output on failure.
    async fn read_output(&self, pods: &Api<Pod>, pod_name: &str) -> Result<String, kube::Error> {
        pods.logs(
            pod_name,
            &LogParams {
                container: Some(super::TOOL_CONTAINER_NAME.to_string()),
                limit_bytes: Some(self.tool_output_max_bytes as i64 + 1), // +1: detects "more than the cap"
                ..LogParams::default()
            },
        )
        .await
    }

    /// Returns how the tool container's pod ended (`wait_for_pod_exit`): a terminated container with Kubernetes' own
    /// termination `reason`, or a kubelet eviction.
    pub(super) async fn wait_for_exit_code(&self, pods: &Api<Pod>, pod_name: &str) -> anyhow::Result<PodExit> {
        wait_for_pod_exit(|| pods.get(pod_name), POLL_INTERVAL, EVICTION_SETTLE).await
    }

    /// The kubelet's `Evicted` Event message for the pod, if any. A list error is logged and reads as "no event": the
    /// eviction detection then falls back to the pod status (a coordinator upgraded before its RBAC must not fail tool calls).
    pub(super) async fn eviction_event(&self, pod_name: &str) -> Option<String> {
        let events: Api<Event> = Api::namespaced(self.client.clone(), &self.namespace);
        let lp = ListParams::default().fields(&format!("involvedObject.name={pod_name},reason=Evicted"));
        match events.list(&lp).await {
            Ok(list) => eviction_event_message(&list.items, pod_name),
            Err(e) => {
                tracing::warn!(
                    pod = %pod_name,
                    error = %e,
                    "could not read the pod's events; eviction detection falls back to the pod status"
                );
                None
            }
        }
    }
}

#[cfg(test)]
mod mock_apiserver_tests {
    //! Fix round 1 (R-G1-2 #3): closes the mutation gap the spec review
    //! found -- `kube::Client::new(service, ns)` (kube 0.95) accepts any
    //! `tower::Service`, so these tests build a REAL `K8sJobRunner` over a
    //! fake, non-cluster apiserver and call the private `attempt` method
    //! directly, asserting the opaque per-call `JobResult::Error` this fix
    //! exists to produce. `attempt`/`run_and_collect` issue their apiserver
    //! calls strictly SEQUENTIALLY, never concurrently, for one call -- a
    //! plain call-counter, not request parsing, is enough to pick exactly
    //! which call in the sequence fails.

    use super::*;
    use crate::jobs::{JobResult, ToolInvocation, ToolManifestRow};
    use bytes::Bytes;
    use http_body_util::{BodyExt, Full};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    fn tool() -> ToolManifestRow {
        ToolManifestRow {
            sandbox: None,
            volumes: Vec::new(),
        requires_approval: false,
        parallel_safe: false,
        user_services: false,
            uses: Default::default(),
            name: "http_get".to_string(),
            image: "example.com/tool@sha256:5555555555555555555555555555555555555555555555555555555555555555".to_string(),
            description: "fetches a URL".to_string(),
            args_json_schema: serde_json::json!({}),
            credentials: vec![],
            resources: serde_json::json!({}),
            timeout_seconds: 30,
            needs_workspace: false,
            identity_claims: None,
            background_deadline_seconds: None,
            background_reporting: false,
            scratch_mib: None,
            run_as: None,
            shm_mib: None,
            exec: None,
            network: None,
        }
    }

    fn invocation() -> ToolInvocation {
        ToolInvocation {
            exec_spec: None,
            mounts: Vec::new(),
            job_id: Some(uuid::Uuid::from_u128(0x42)),
            tool: "http_get".to_string(),
            arguments: serde_json::json!({}),
            turn_id: "turn-00000001".to_string(),
            workspace: "/workspace/turn-00000001".to_string(),
            scope: kubeclaw_broker::ScopeClaim::Unscoped,
            egress_admitted: None,
        }
    }

    /// One scripted response per apiserver call this test cares about, in
    /// call order. `EchoRequest` succeeds, echoing the just-posted request
    /// body back as the response -- valid for every `create` this runner
    /// issues, since the exact bytes it just serialized obviously
    /// deserialize back into the same type. `Fail` fails with the given
    /// HTTP status and an empty body, which is what drives the
    /// `?`-conversion sites under test. A call past the end of the script
    /// (in practice: `JobCleanupGuard`'s own best-effort `delete`s, fired
    /// from a detached `tokio::spawn` task on `Drop`, whose `Result` is
    /// always discarded by the guard itself) gets a benign empty success
    /// rather than panicking -- that cleanup is a real, expected part of
    /// every one of these paths, not a test bug to catch.
    enum MockResponse {
        EchoRequest,
        Fail(u16),
    }

    /// Builds a `kube::Client` over a fake, in-process apiserver, plus the
    /// call counter so each test can assert exactly how many calls were
    /// made -- the positive-control half of every assertion below: proving
    /// the opaque failure fired at the SPECIFIC call this test targets,
    /// not earlier (which would mean the test is vacuous) or never
    /// (which would mean the conversion didn't fire at all).
    fn mock_client(script: Vec<MockResponse>) -> (kube::Client, Arc<AtomicUsize>) {
        let (client, calls, _) = mock_client_recording(script);
        (client, calls)
    }

    /// The real apiserver assigns a Job its uid on create; the echo does the same (the Secret's ownerReference needs it).
    fn with_job_uid(body: Bytes) -> Bytes {
        match serde_json::from_slice::<serde_json::Value>(&body) {
            Ok(mut v) if v["kind"] == "Job" => {
                v["metadata"]["uid"] = serde_json::json!("job-uid-1");
                Bytes::from(v.to_string())
            }
            _ => body,
        }
    }

    /// Request bodies (in call order) the mock apiserver received.
    type Bodies = Arc<std::sync::Mutex<Vec<Bytes>>>;

    fn mock_client_recording(
        script: Vec<MockResponse>,
    ) -> (kube::Client, Arc<AtomicUsize>, Bodies) {
        let bodies: Bodies = Arc::new(std::sync::Mutex::new(Vec::new()));
        let bodies_for_svc = bodies.clone();
        let script = Arc::new(script);
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_for_svc = calls.clone();
        let svc = tower::service_fn(move |req: http::Request<kube::client::Body>| {
            let script = script.clone();
            let calls = calls_for_svc.clone();
            let bodies_for_svc = bodies_for_svc.clone();
            async move {
                let idx = calls.fetch_add(1, Ordering::SeqCst);
                let (status, body_bytes): (u16, Bytes) = match script.get(idx) {
                    Some(MockResponse::EchoRequest) => {
                        let bytes = req
                            .into_body()
                            .collect()
                            .await
                            .expect("reading the mock request body")
                            .to_bytes();
                        let bytes = with_job_uid(bytes);
                        bodies_for_svc.lock().unwrap().push(bytes.clone());
                        (200, bytes)
                    }
                    Some(MockResponse::Fail(code)) => (*code, Bytes::new()),
                    // Past the scripted calls: the guard's own cleanup
                    // deletes, whose Result the guard discards -- see
                    // `MockResponse`'s own doc comment.
                    None => (200, Bytes::new()),
                };
                let resp = http::Response::builder()
                    .status(status)
                    .header("content-type", "application/json")
                    .body(Full::new(body_bytes))
                    .expect("building the mock response");
                Ok::<_, std::convert::Infallible>(resp)
            }
        });
        (
            kube::Client::new(svc, "kubeclaw".to_string()),
            calls,
            bodies,
        )
    }

    fn runner(client: kube::Client) -> K8sJobRunner {
        runner_with_catalog(client, Catalog::default())
    }

    fn catalog_entry(id: &str, envs: &[(&str, &str)]) -> kubeclaw_broker::CatalogEntry {
        kubeclaw_broker::CatalogEntry {
            requests: None,
            websocket: false,
            id: id.to_string(),
            destination: kubeclaw_broker::Destination::Host {
                host: "x.svc.cluster.local".into(),
                port: 80,
            },
            scheme: Default::default(),
            position: kubeclaw_broker::CredentialPosition::Header,
            base_url_envs: envs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            credential_ref: None,
        }
    }

    fn runner_with_catalog(client: kube::Client, catalog: Catalog) -> K8sJobRunner {
        K8sJobRunner::new(
            client,
            "kubeclaw".to_string(),
            KeyRing::generate("k1"),
            catalog,
            "10.96.0.53".to_string(),
            "kubeclaw-coordinator:test".to_string(),
        )
        .with_job_registry(crate::jobs::k8s::pod_record::fake::FakeRegistry::arc())
    }

    fn principal() -> PrincipalId {
        PrincipalId(uuid::Uuid::new_v4())
    }

    fn assert_opaque_tool_failure(result: anyhow::Result<JobResult>) {
        assert_eq!(
            result.expect("a main-container infra failure must not propagate as Err"),
            JobResult::Error {
                exit_code: 1,
                stderr_tail: "the tool could not be run".to_string(),
            }
        );
    }

    /// Covers conversion #1 (fix round 1, R-G1-2): `resolve_base_url_envs`
    /// erroring (a tool declaring a credential with no matching catalog
    /// entry) fails only this tool call. A config failure creates NOTHING:
    /// the env resolution runs before the token Secret is created.
    #[tokio::test]
    async fn resolve_base_url_envs_error_fails_only_this_tool_call() {
        let (client, calls) = mock_client(vec![MockResponse::EchoRequest]);
        let runner = runner(client);
        let mut t = tool();
        t.credentials = vec!["no-such-credential".to_string()];

        let result = runner
            .attempt(&t, &invocation(), &principal(), &[], None, None)
            .await;
        assert_opaque_tool_failure(result);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "a catalog config failure must not create the token Secret"
        );
    }

    /// Covers conversion #2 (fix round 1, R-G1-2) for the C1 order: the Job is created FIRST, so its own `create`
    /// failing is the first apiserver call and fails only this tool call.
    #[tokio::test]
    async fn jobs_create_error_fails_only_this_tool_call() {
        let (client, calls) = mock_client(vec![MockResponse::Fail(500)]);
        let runner = runner(client);

        let result = runner
            .attempt(&tool(), &invocation(), &principal(), &[], None, None)
            .await;
        assert_opaque_tool_failure(result);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "must fail on the very first apiserver call"
        );
    }

    /// The token Secret's `create` (the second call) failing fails only this tool call, in the same class as the Job's.
    #[tokio::test]
    async fn secrets_create_error_fails_only_this_tool_call() {
        let (client, calls) = mock_client(vec![MockResponse::EchoRequest, MockResponse::Fail(500)]);
        let runner = runner(client);

        let result = runner
            .attempt(&tool(), &invocation(), &principal(), &[], None, None)
            .await;
        assert_opaque_tool_failure(result);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "must reach the Secret create (call #2) after the Job create succeeds"
        );
    }

    /// Covers `wait_for_pod` erroring (an apiserver `list` failure) --
    /// both the Secret create and the Job create must succeed first.
    #[tokio::test]
    async fn wait_for_pod_list_error_fails_only_this_tool_call() {
        let (client, calls) = mock_client(vec![
            MockResponse::EchoRequest,
            MockResponse::EchoRequest,
            MockResponse::Fail(500),
        ]);
        let runner = runner(client);

        let result = runner
            .attempt(&tool(), &invocation(), &principal(), &[], None, None)
            .await;
        assert_opaque_tool_failure(result);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            3,
            "must reach the pod list (call #3) after both creates succeed"
        );
    }

    fn llm_tool() -> ToolManifestRow {
        let mut t = tool();
        t.uses = kubeclaw_store::registry::Uses {
            llm: true,
            capabilities: vec![],
            ..Default::default()
        };
        t
    }

    fn gateway_catalog() -> Catalog {
        Catalog {
            entries: vec![catalog_entry(
                "kubeclaw-gateway",
                &[("ANTHROPIC_BASE_URL", "http://b/kubeclaw-gateway")],
            )],
        }
    }

    /// Spec §3.5: the per-job Secret carries an `identity` key only when one is passed, and
    /// the Job spec never contains the token.
    #[tokio::test]
    async fn the_secret_carries_the_identity_and_the_job_spec_never_contains_it() {
        let script = || {
            vec![
                MockResponse::EchoRequest,
                MockResponse::EchoRequest,
                MockResponse::Fail(500),
            ]
        };
        let (client, _calls, bodies) = mock_client_recording(script());
        let mut t = tool();
        t.identity_claims =
            Some(serde_json::from_value(serde_json::json!({"email": true})).unwrap());
        let _ = runner(client)
            .attempt(&t, &invocation(), &principal(), &[], None, Some("itok"))
            .await;
        let bodies = bodies.lock().unwrap().clone();
        assert_eq!(bodies.len(), 2, "Job create then Secret create");
        let secret: serde_json::Value = serde_json::from_slice(&bodies[1]).unwrap();
        assert_eq!(secret["stringData"]["identity"], "itok");
        assert!(secret["stringData"]["token"].is_string());
        assert!(secret["stringData"].get("delegation").is_none());
        let job: serde_json::Value = serde_json::from_slice(&bodies[0]).unwrap();
        let mounts = job["spec"]["template"]["spec"]["containers"][0]["volumeMounts"]
            .as_array()
            .unwrap()
            .clone();
        assert!(mounts
            .iter()
            .any(|m| m["mountPath"] == "/var/run/kubeclaw/identity"));
        assert!(
            !String::from_utf8_lossy(&bodies[0]).contains("itok"),
            "the token is only ever in the Secret"
        );
        // positive control: no identity passed -> no key, no mount
        let (client, _calls, bodies) = mock_client_recording(script());
        let _ = runner(client)
            .attempt(&tool(), &invocation(), &principal(), &[], None, None)
            .await;
        let bodies = bodies.lock().unwrap().clone();
        let secret: serde_json::Value = serde_json::from_slice(&bodies[1]).unwrap();
        assert!(secret["stringData"].get("identity").is_none());
        let job: serde_json::Value = serde_json::from_slice(&bodies[0]).unwrap();
        assert!(
            !job["spec"]["template"]["spec"]["containers"][0]["volumeMounts"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["mountPath"] == "/var/run/kubeclaw/identity")
        );
    }

    /// F8: the per-job Secret carries a `delegation` key only when one is
    /// passed, and the Job's env wires `ANTHROPIC_API_KEY` to it by
    /// `secretKeyRef` plus `ANTHROPIC_BASE_URL` from the gateway entry.
    #[tokio::test]
    async fn the_secret_carries_the_delegation_and_the_job_env_references_it() {
        let script = || {
            vec![
                MockResponse::EchoRequest,
                MockResponse::EchoRequest,
                MockResponse::Fail(500),
            ]
        };
        let (client, _calls, bodies) = mock_client_recording(script());
        let runner = runner_with_catalog(client, gateway_catalog());
        let _ = runner
            .attempt(
                &llm_tool(),
                &invocation(),
                &principal(),
                &[],
                Some("dtok"),
                None,
            )
            .await;
        let bodies = bodies.lock().unwrap().clone();
        assert_eq!(bodies.len(), 2, "Job create then Secret create");
        let secret: serde_json::Value = serde_json::from_slice(&bodies[1]).unwrap();
        assert_eq!(secret["stringData"]["delegation"], "dtok");
        assert!(secret["stringData"]["token"].is_string());
        let job: serde_json::Value = serde_json::from_slice(&bodies[0]).unwrap();
        let container = &job["spec"]["template"]["spec"]["containers"][0];
        let env = container["env"].as_array().unwrap();
        let key = env
            .iter()
            .find(|e| e["name"] == "ANTHROPIC_API_KEY")
            .expect("ANTHROPIC_API_KEY");
        assert_eq!(
            key["valueFrom"]["secretKeyRef"]["name"],
            secret["metadata"]["name"]
        );
        assert_eq!(key["valueFrom"]["secretKeyRef"]["key"], "delegation");
        assert!(key.get("value").is_none());
        assert!(env.iter().any(
            |e| e["name"] == "ANTHROPIC_BASE_URL" && e["value"] == "http://b/kubeclaw-gateway"
        ));
        assert!(!String::from_utf8_lossy(&bodies[0]).contains("dtok"));

        // Positive control: no delegation passed -> no key, no env, no mount.
        let (client, _calls, bodies) = mock_client_recording(script());
        let runner = runner_with_catalog(client, gateway_catalog());
        let _ = runner
            .attempt(&llm_tool(), &invocation(), &principal(), &[], None, None)
            .await;
        let bodies = bodies.lock().unwrap().clone();
        assert_eq!(bodies.len(), 2);
        let secret: serde_json::Value = serde_json::from_slice(&bodies[1]).unwrap();
        assert!(secret["stringData"].get("delegation").is_none());
        assert!(secret["stringData"]["token"].is_string());
        let job: serde_json::Value = serde_json::from_slice(&bodies[0]).unwrap();
        let container = &job["spec"]["template"]["spec"]["containers"][0];
        assert!(!container["env"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["name"] == "ANTHROPIC_API_KEY"));
    }

    #[test]
    fn gateway_base_url_envs_missing_entry_is_an_error() {
        let err = gateway_base_url_envs(&Catalog::default()).unwrap_err();
        assert!(err.to_string().contains("kubeclaw-gateway"));
        // positive control
        let envs = gateway_base_url_envs(&gateway_catalog()).unwrap();
        assert_eq!(envs["ANTHROPIC_BASE_URL"], "http://b/kubeclaw-gateway");
    }

    /// A `uses.llm` tool with no gateway entry fails only this call, before
    /// any Secret is created (positive control: with the entry it goes on to
    /// the Secret and Job creates).
    #[tokio::test]
    async fn missing_gateway_entry_fails_only_this_tool_call() {
        let (client, calls) = mock_client(vec![MockResponse::EchoRequest]);
        let result = runner(client)
            .attempt(
                &llm_tool(),
                &invocation(),
                &principal(),
                &[],
                Some("d"),
                None,
            )
            .await;
        assert_opaque_tool_failure(result);
        assert_eq!(calls.load(Ordering::SeqCst), 0, "no Secret create");

        let (client, calls) = mock_client(vec![MockResponse::EchoRequest, MockResponse::Fail(500)]);
        let result = runner_with_catalog(client, gateway_catalog())
            .attempt(
                &llm_tool(),
                &invocation(),
                &principal(),
                &[],
                Some("d"),
                None,
            )
            .await;
        assert_opaque_tool_failure(result);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "control reaches Job create"
        );
    }

    /// Carried from Task 4 review: a declared credential and the gateway
    /// entry setting the SAME env key at run time must fail the call, not
    /// silently pick one.
    #[tokio::test]
    async fn a_credential_and_the_gateway_setting_the_same_env_key_fails_the_call() {
        let collide = Catalog {
            entries: vec![
                catalog_entry(
                    "kubeclaw-gateway",
                    &[("ANTHROPIC_BASE_URL", "http://b/kubeclaw-gateway")],
                ),
                catalog_entry("anthropic", &[("ANTHROPIC_BASE_URL", "http://b/anthropic")]),
            ],
        };
        let mut t = llm_tool();
        t.credentials = vec!["anthropic".to_string()];
        let (client, calls) = mock_client(vec![MockResponse::EchoRequest, MockResponse::Fail(500)]);
        let result = runner_with_catalog(client, collide)
            .attempt(&t, &invocation(), &principal(), &[], Some("d"), None)
            .await;
        assert_opaque_tool_failure(result);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "fails before the Secret create"
        );

        // Positive control: a different key does not collide.
        let ok = Catalog {
            entries: vec![
                catalog_entry(
                    "kubeclaw-gateway",
                    &[("ANTHROPIC_BASE_URL", "http://b/kubeclaw-gateway")],
                ),
                catalog_entry("anthropic", &[("OTHER_BASE_URL", "http://b/anthropic")]),
            ],
        };
        let (client, calls) = mock_client(vec![MockResponse::EchoRequest, MockResponse::Fail(500)]);
        let result = runner_with_catalog(client, ok)
            .attempt(&t, &invocation(), &principal(), &[], Some("d"), None)
            .await;
        assert_opaque_tool_failure(result);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "control reaches Job create"
        );
    }

    /// The gateway operations a tool can declare via `uses.<op>`, with the base-URL env each gets.
    const GATEWAY_OPS: [(&str, &str); 2] = [
        ("embeddings", "KUBECLAW_EMBEDDINGS_BASE_URL"),
        ("chat", "KUBECLAW_CHAT_BASE_URL"),
    ];

    /// A tool declaring exactly `uses.<op>`.
    fn op_tool(op: &str) -> ToolManifestRow {
        let mut t = tool();
        t.uses = kubeclaw_store::registry::Uses {
            embeddings: op == "embeddings",
            chat: op == "chat",
            ..Default::default()
        };
        t
    }

    /// A13/clarification 11: `uses.attachments` alone gives the Job the delegation (secretKeyRef) and KUBECLAW_GATEWAY_URL
    /// (the gateway root), and no other gateway env; a tool without it gets neither.
    #[tokio::test]
    async fn an_attachments_tool_job_gets_the_gateway_url_and_the_delegation_and_nothing_else() {
        let script = || vec![MockResponse::EchoRequest, MockResponse::EchoRequest, MockResponse::Fail(500)];
        let env_of = |bodies: &Bodies| {
            let b = bodies.lock().unwrap().clone();
            let job: serde_json::Value = serde_json::from_slice(&b[0]).unwrap();
            job["spec"]["template"]["spec"]["containers"][0]["env"].as_array().unwrap().clone()
        };
        let mut with = tool();
        with.uses = kubeclaw_store::registry::Uses { attachments: true, ..Default::default() };
        let (client, _calls, bodies) = mock_client_recording(script());
        let _ = runner_with_catalog(client, gateway_catalog())
            .attempt(&with, &invocation(), &principal(), &[], Some("dtok"), None)
            .await;
        let env = env_of(&bodies);
        assert!(env.iter().any(|e| e["name"] == "KUBECLAW_GATEWAY_URL" && e["value"] == "http://b/kubeclaw-gateway"), "{env:?}");
        assert!(env.iter().any(|e| e["name"] == "KUBECLAW_DELEGATION_TOKEN" && e["valueFrom"]["secretKeyRef"]["key"] == "delegation"));
        assert!(!env.iter().any(|e| ["ANTHROPIC_API_KEY", "ANTHROPIC_BASE_URL", "KUBECLAW_EMBEDDINGS_BASE_URL", "KUBECLAW_CHAT_BASE_URL"]
            .iter().any(|n| e["name"] == *n)));
        assert!(!String::from_utf8_lossy(&bodies.lock().unwrap()[0]).contains("dtok"), "token only in the Secret");
        // Control / golden: the identical tool without the flag carries none of it.
        let (client, _calls, bodies) = mock_client_recording(script());
        let _ = runner_with_catalog(client, gateway_catalog())
            .attempt(&tool(), &invocation(), &principal(), &[], Some("dtok"), None)
            .await;
        let env = env_of(&bodies);
        assert!(!env.iter().any(|e| e["name"] == "KUBECLAW_GATEWAY_URL" || e["name"] == "KUBECLAW_DELEGATION_TOKEN"), "{env:?}");
    }

    /// R2 (embeddings) and chat spec §3.9: the Job `attempt` builds for an embeddings-only or a
    /// chat-only tool carries the computed gateway URL, the delegation by secretKeyRef and no
    /// ANTHROPIC env; a tool declaring BOTH operations gets both URLs from the one derivation;
    /// control: a `uses.llm` tool gets the reverse.
    #[tokio::test]
    async fn a_gateway_op_tool_job_gets_the_computed_gateway_url_and_no_anthropic_env() {
        let script = || {
            vec![
                MockResponse::EchoRequest,
                MockResponse::EchoRequest,
                MockResponse::Fail(500),
            ]
        };
        let env_of = |bodies: &Bodies| {
            let b = bodies.lock().unwrap().clone();
            let job: serde_json::Value = serde_json::from_slice(&b[0]).unwrap();
            job["spec"]["template"]["spec"]["containers"][0]["env"]
                .as_array()
                .unwrap()
                .clone()
        };
        let mut both = op_tool("chat");
        both.uses.embeddings = true;
        let mut cases: Vec<(ToolManifestRow, Vec<&str>)> = GATEWAY_OPS
            .iter()
            .map(|(op, url)| (op_tool(op), vec![*url]))
            .collect();
        cases.push((both, GATEWAY_OPS.iter().map(|(_, url)| *url).collect()));
        for (tool, want) in cases {
            let (client, _calls, bodies) = mock_client_recording(script());
            let _ = runner_with_catalog(client, gateway_catalog())
                .attempt(&tool, &invocation(), &principal(), &[], Some("dtok"), None)
                .await;
            let env = env_of(&bodies);
            for n in &want {
                assert!(
                    env.iter()
                        .any(|e| e["name"] == *n && e["value"] == "http://b/kubeclaw-gateway"),
                    "{n}: {env:?}"
                );
            }
            for (_, url) in GATEWAY_OPS {
                assert_eq!(
                    env.iter().any(|e| e["name"] == url),
                    want.contains(&url),
                    "{url}: only a declared operation gets its URL"
                );
            }
            assert!(env.iter().any(|e| e["name"] == "KUBECLAW_DELEGATION_TOKEN"
                && e["valueFrom"]["secretKeyRef"]["key"] == "delegation"));
            assert!(!env
                .iter()
                .any(|e| e["name"] == "ANTHROPIC_BASE_URL" || e["name"] == "ANTHROPIC_API_KEY"));
            assert!(
                !String::from_utf8_lossy(&bodies.lock().unwrap()[0]).contains("dtok"),
                "token only in the Secret"
            );
        }
        let (client, _calls, bodies) = mock_client_recording(script());
        let _ = runner_with_catalog(client, gateway_catalog())
            .attempt(
                &llm_tool(),
                &invocation(),
                &principal(),
                &[],
                Some("dtok"),
                None,
            )
            .await;
        let env = env_of(&bodies);
        assert!(env.iter().any(|e| e["name"] == "ANTHROPIC_BASE_URL"));
        assert!(!env
            .iter()
            .any(|e| GATEWAY_OPS.iter().any(|(_, u)| e["name"] == *u)
                || e["name"] == "KUBECLAW_DELEGATION_TOKEN"));
    }

    /// A missing gateway entry, or one without ANTHROPIC_BASE_URL, fails only this call for an
    /// embeddings tool and a chat tool alike: the Job `attempt` fails opaquely BEFORE any Secret is
    /// created; the derivation's message names the `uses` key; positive control: with the entry the
    /// same tool reaches the Secret and Job creates.
    #[tokio::test]
    async fn a_gateway_op_tool_without_a_gateway_base_url_fails_only_this_call() {
        for (op, _) in GATEWAY_OPS {
            for catalog in [
                Catalog { entries: vec![] },
                Catalog {
                    entries: vec![catalog_entry(
                        "kubeclaw-gateway",
                        &[("OTHER_BASE_URL", "http://b/x")],
                    )],
                },
            ] {
                let (client, calls) =
                    mock_client(vec![MockResponse::EchoRequest, MockResponse::Fail(500)]);
                assert_opaque_tool_failure(
                    runner_with_catalog(client, catalog.clone())
                        .attempt(
                            &op_tool(op),
                            &invocation(),
                            &principal(),
                            &[],
                            Some("d"),
                            None,
                        )
                        .await,
                );
                assert_eq!(calls.load(Ordering::SeqCst), 0, "{op}: no Secret create");
                let err = gateway_operation_base_url(&catalog, &format!("uses.{op}"))
                    .unwrap_err()
                    .to_string();
                assert!(err.contains("kubeclaw-gateway"), "{err}");
            }
            let err = gateway_operation_base_url(&Catalog { entries: vec![] }, &format!("uses.{op}"))
                .unwrap_err()
                .to_string();
            assert!(err.contains(&format!("uses.{op}")), "{err}");
            // positive control: with the entry it goes on to the Secret and Job creates
            let (client, calls) =
                mock_client(vec![MockResponse::EchoRequest, MockResponse::Fail(500)]);
            assert_opaque_tool_failure(
                runner_with_catalog(client, gateway_catalog())
                    .attempt(
                        &op_tool(op),
                        &invocation(),
                        &principal(),
                        &[],
                        Some("d"),
                        None,
                    )
                    .await,
            );
            assert_eq!(
                calls.load(Ordering::SeqCst),
                2,
                "{op}: control reaches Job create"
            );
            assert_eq!(
                gateway_operation_base_url(&gateway_catalog(), &format!("uses.{op}")).unwrap(),
                "http://b/kubeclaw-gateway"
            );
        }
    }

    #[tokio::test]
    async fn background_reporting_adds_the_gateway_url_only_and_names_itself_when_the_entry_is_missing() {
        let (client, _) = mock_client(vec![]);
        let runner = runner_with_catalog(client, gateway_catalog());
        let mut t = tool();
        t.background_deadline_seconds = Some(60);
        t.background_reporting = true;
        let envs = runner.resolved_envs(&t, &ServiceGrant::default()).unwrap();
        assert_eq!(envs.get("KUBECLAW_GATEWAY_URL").map(String::as_str), Some("http://b/kubeclaw-gateway"));
        for other in ["KUBECLAW_EMBEDDINGS_BASE_URL", "KUBECLAW_CHAT_BASE_URL", "ANTHROPIC_BASE_URL"] {
            assert!(!envs.contains_key(other), "{other}: reporting alone adds only the gateway URL");
        }
        // control: a plain tool gets none
        assert!(!runner.resolved_envs(&tool(), &ServiceGrant::default()).unwrap().contains_key("KUBECLAW_GATEWAY_URL"));
        // missing entry: the reporting text; with uses.attachments declared too, the attachments text wins (checked first)
        let (client, _) = mock_client(vec![]);
        let empty = runner_with_catalog(client, Catalog { entries: vec![] });
        let err = empty.resolved_envs(&t, &ServiceGrant::default()).unwrap_err().to_string();
        assert_eq!(err, "tool declares background.reporting but the catalog has no 'kubeclaw-gateway' entry");
        t.uses.attachments = true;
        let err = empty.resolved_envs(&t, &ServiceGrant::default()).unwrap_err().to_string();
        assert!(err.contains("uses.attachments"), "{err}");
        // both declared with the entry present: ONE url (the map insert is idempotent)
        let (client, _) = mock_client(vec![]);
        let both = runner_with_catalog(client, gateway_catalog()).resolved_envs(&t, &ServiceGrant::default()).unwrap();
        assert_eq!(both.get("KUBECLAW_GATEWAY_URL").map(String::as_str), Some("http://b/kubeclaw-gateway"));
    }

    /// A9: the Job env wires `ANTHROPIC_API_KEY` to the delegation Secret by
    /// `secretKeyRef`; a catalog entry whose `base_url_envs` also sets that name
    /// would produce a duplicate env entry, so the tool is refused before any
    /// Secret exists.
    #[tokio::test]
    async fn a_base_url_env_named_anthropic_api_key_is_refused_before_any_create() {
        let catalog = |key: &str| Catalog {
            entries: vec![
                catalog_entry(
                    "kubeclaw-gateway",
                    &[("ANTHROPIC_BASE_URL", "http://b/kubeclaw-gateway")],
                ),
                catalog_entry("anthropic", &[(key, "http://b/anthropic")]),
            ],
        };
        let mut t = llm_tool();
        t.credentials = vec!["anthropic".to_string()];
        // Positive control: an ordinary key reaches the Secret and Job creates.
        let (client, calls) = mock_client(vec![MockResponse::EchoRequest, MockResponse::Fail(500)]);
        let result = runner_with_catalog(client, catalog("OTHER_BASE_URL"))
            .attempt(&t, &invocation(), &principal(), &[], Some("d"), None)
            .await;
        assert_opaque_tool_failure(result);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "control reaches Job create"
        );

        // All five reserved names, written out LITERALLY (never the constant: a mutant that shrinks
        // `RESERVED_DELEGATION_ENVS` must die here), for an llm tool AND an embeddings tool.
        let mut e = op_tool("embeddings");
        e.credentials = vec!["anthropic".to_string()];
        // positive control for the embeddings tool: an ordinary key reaches Job create
        let (client, calls) = mock_client(vec![MockResponse::EchoRequest, MockResponse::Fail(500)]);
        assert_opaque_tool_failure(
            runner_with_catalog(client, catalog("OTHER_BASE_URL"))
                .attempt(&e, &invocation(), &principal(), &[], Some("d"), None)
                .await,
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "control reaches Job create"
        );
        for reserved in [
            "ANTHROPIC_API_KEY",
            "KUBECLAW_DELEGATION_TOKEN",
            "KUBECLAW_EMBEDDINGS_BASE_URL",
            "KUBECLAW_CHAT_BASE_URL",
            "KUBECLAW_GATEWAY_URL",
        ] {
            for tool in [&t, &e] {
                let (client, calls) =
                    mock_client(vec![MockResponse::EchoRequest, MockResponse::Fail(500)]);
                assert_opaque_tool_failure(
                    runner_with_catalog(client, catalog(reserved))
                        .attempt(tool, &invocation(), &principal(), &[], Some("d"), None)
                        .await,
                );
                assert_eq!(
                    calls.load(Ordering::SeqCst),
                    0,
                    "{reserved}: refused before any create"
                );
            }
        }
    }

    fn a_grant(descriptor: kubeclaw_broker::token::SvcDescriptor) -> crate::jobs::ServiceGrant {
        let mut g = crate::jobs::ServiceGrant::default();
        g.service_ids.push("crm".to_string());
        g.envs.insert(
            "KUBECLAW_SERVICE_CRM_URL".to_string(),
            format!("http://broker.test:8443/s/{}", descriptor.id),
        );
        g.descriptors.push(descriptor);
        g
    }

    fn a_descriptor(owner: Option<uuid::Uuid>) -> kubeclaw_broker::token::SvcDescriptor {
        kubeclaw_broker::token::SvcDescriptor {
            id: uuid::Uuid::new_v4(),
            owner,
            host: "crm.acme.test".to_string(),
            port: 443,
            path_prefix: String::new(),
            position: kubeclaw_broker::token::ServicePosition::Bearer,
            secret: kubeclaw_broker::token::SvcSecret::Managed {
                key: "k".to_string(),
            },
            template: false,
        }
    }

    /// The token Secret the Job mounts carries the signed descriptors, the principal, and only the STATIC credentials in `creds`.
    #[tokio::test]
    async fn the_token_secret_carries_the_descriptors_and_leaves_service_names_out_of_creds() {
        let (client, _calls, bodies) =
            mock_client_recording(vec![MockResponse::EchoRequest, MockResponse::EchoRequest, MockResponse::Fail(500)]);
        let ring = KeyRing::generate("k1");
        let runner = K8sJobRunner::new(
            client,
            "kubeclaw".to_string(),
            ring.clone(),
            Catalog::default(),
            "10.96.0.53".to_string(),
            "kubeclaw-coordinator:test".to_string(),
        )
        .with_job_registry(crate::jobs::k8s::pod_record::fake::FakeRegistry::arc());
        let p = principal();
        let d = a_descriptor(Some(p.0));
        let mut t = tool();
        t.credentials = vec!["crm".to_string()];
        let result = runner
            .attempt_with(&t, &invocation(), &p, &[], None, None, &a_grant(d.clone()))
            .await;
        assert_opaque_tool_failure(result); // the pod wait is scripted to fail; the Secret create was the second call
        let secret: serde_json::Value = serde_json::from_slice(&bodies.lock().unwrap()[1]).unwrap();
        let token = secret["stringData"]["token"]
            .as_str()
            .expect("the token Secret carries a token");
        let claims = ring.verify(token).unwrap();
        assert_eq!(claims.svc, vec![d]);
        assert_eq!(claims.pri, p.0.to_string());
        assert!(
            claims.creds.is_empty(),
            "a service name is a descriptor, never a catalog credential id: {:?}",
            claims.creds
        );
        let now = chrono::Utc::now().timestamp();
        assert!(
            claims.svc_exp > now && claims.svc_exp <= now + 900 && claims.svc_exp <= claims.exp
        );
        assert!(
            (claims.exp - now - (t.timeout_seconds as i64 + TIMEOUT_SLACK.as_secs() as i64)).abs()
                <= 5,
            "the foreground token keeps timeout + slack"
        );
    }

    #[tokio::test]
    async fn resolved_envs_folds_service_envs_skips_service_ids_and_refuses_collisions() {
        let mut catalog = Catalog::default();
        catalog.entries.push(catalog_entry(
            "brave",
            &[("BRAVE_BASE_URL", "http://broker/brave")],
        ));
        let (client, _) = mock_client(vec![]);
        let runner = runner_with_catalog(client, catalog);
        let mut t = tool();
        t.credentials = vec!["brave".to_string(), "crm".to_string()];
        let grant = a_grant(a_descriptor(None));
        let envs = runner.resolved_envs(&t, &grant).unwrap();
        assert_eq!(
            envs.get("BRAVE_BASE_URL").map(String::as_str),
            Some("http://broker/brave")
        );
        assert!(envs["KUBECLAW_SERVICE_CRM_URL"].starts_with("http://broker.test:8443/s/"));
        // Without the grant the dangling name is still the old catalog error (the skip is by grant, not blanket).
        assert!(runner.resolved_envs(&t, &Default::default()).is_err());
        // A service env that collides with a catalog env, or names a reserved env, is refused.
        let mut clash = grant.clone();
        clash
            .envs
            .insert("BRAVE_BASE_URL".to_string(), "x".to_string());
        assert!(runner.resolved_envs(&t, &clash).is_err());
        let mut reserved = grant.clone();
        reserved
            .envs
            .insert("KUBECLAW_DELEGATION_TOKEN".to_string(), "x".to_string());
        assert!(runner.resolved_envs(&t, &reserved).is_err());
    }
}

/// Integration tests for `attach_and_feed_stdin` against a local fake attach websocket server (a real
/// `kube::Client` over plain http, speaking kube's `v4.channel.k8s.io` subprotocol).
#[cfg(test)]
mod stdin_delivery_tests {
    use super::*;
    use futures::StreamExt;
    use std::sync::{Arc, Mutex};
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
    use tokio_tungstenite::tungstenite::Message;

    #[derive(Clone, Copy)]
    enum Mode {
        /// Drop the TCP connection (no close handshake) right after the first binary stdin frame.
        DropAfterFirstFrame,
        /// Read every frame until the client's close frame.
        ReadUntilClose,
    }

    /// Serves one attach upgrade; returns the port and the stdin bytes (channel byte stripped) received.
    async fn fake_attach_server(mode: Mode) -> (u16, Arc<Mutex<Vec<u8>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let got: Arc<Mutex<Vec<u8>>> = Arc::default();
        let got_task = got.clone();
        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_hdr_async(tcp, |_: &Request, mut resp: Response| {
                resp.headers_mut()
                    .insert("sec-websocket-protocol", "v4.channel.k8s.io".parse().unwrap());
                Ok(resp)
            })
            .await
            .expect("ws upgrade");
            while let Some(Ok(msg)) = ws.next().await {
                match msg {
                    Message::Binary(b) if b.first() == Some(&0) => {
                        got_task.lock().unwrap().extend_from_slice(&b[1..]);
                        if matches!(mode, Mode::DropAfterFirstFrame) {
                            drop(ws); // abrupt: no close frame
                            return;
                        }
                    }
                    Message::Close(_) => return,
                    _ => {}
                }
            }
        });
        (port, got)
    }

    async fn feed(port: u16, payload: &[u8]) -> anyhow::Result<()> {
        let cfg = kube::Config::new(format!("http://127.0.0.1:{port}").parse().unwrap());
        let client = kube::Client::try_from(cfg).unwrap();
        let runner = K8sJobRunner::new(
            client.clone(),
            "kubeclaw".into(),
            KeyRing::generate("k1"),
            Catalog::default(),
            "10.96.0.53".into(),
            "kubeclaw-coordinator:test".into(),
        );
        let pods: Api<Pod> = Api::namespaced(client, "kubeclaw");
        runner.attach_and_feed_stdin(&pods, "p", "tool", payload).await
    }

    fn big_payload() -> Vec<u8> {
        (0..1500u32).map(|i| b'a' + (i % 26) as u8).collect()
    }

    #[tokio::test]
    async fn a_stream_dying_mid_delivery_is_an_error_not_a_truncated_success() {
        let (port, got) = fake_attach_server(Mode::DropAfterFirstFrame).await;
        let r = feed(port, &big_payload()).await;
        let err = r.expect_err("the attach stream died before the full payload was delivered");
        assert!(format!("{err:#}").contains("container 'tool'"), "error must name the container: {err:#}");
        assert!(got.lock().unwrap().len() < 1500, "the server really did see a truncated payload");
    }

    #[tokio::test]
    async fn a_fully_delivered_payload_succeeds() {
        let (port, got) = fake_attach_server(Mode::ReadUntilClose).await;
        let payload = big_payload();
        feed(port, &payload).await.expect("full delivery");
        // join() returns once the close frame is SENT; give the server task up to 5 s to finish reading.
        for _ in 0..250 {
            if got.lock().unwrap().len() == payload.len() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(*got.lock().unwrap(), payload);
    }
}

/// Command-template tools (docs/specs/2026-11-26-v2-exec-templates.md E1): the executor install init container, volume, mount and command, the
/// feed of the spec, and the install-failure text. The wrapper-tool goldens elsewhere in this file stay unchanged.
#[cfg(test)]
mod exec_tests {
    use super::*;
    use crate::jobs::{JobResult, ToolInvocation, ToolManifestRow};
    use serde_json::{json, Value};

    fn tool(exec: Option<Value>, needs_workspace: bool) -> ToolManifestRow {
        ToolManifestRow {
            sandbox: None,
            volumes: Vec::new(),
            requires_approval: false,
            parallel_safe: false,
            user_services: false,
            uses: Default::default(),
            name: "x_tool".to_string(),
            image: "example.com/x@sha256:1111111111111111111111111111111111111111111111111111111111111111".to_string(),
            description: "d".to_string(),
            args_json_schema: json!({}),
            credentials: vec![],
            resources: json!({}),
            timeout_seconds: 30,
            needs_workspace,
            identity_claims: None,
            background_deadline_seconds: None,
            background_reporting: false,
            scratch_mib: None,
            run_as: None,
            shm_mib: None,
            exec,
            network: None,
        }
    }

    fn inv(spec: Option<Value>) -> ToolInvocation {
        ToolInvocation {
            exec_spec: spec,
            mounts: Vec::new(),
            job_id: Some(uuid::Uuid::from_u128(0x42)),
            tool: "x_tool".into(),
            arguments: json!({"a": 1}),
            turn_id: "turn-1".into(),
            workspace: "/workspace/turn-1".into(),
            scope: kubeclaw_broker::ScopeClaim::Unscoped,
            egress_admitted: None,
        }
    }

    fn spec(t: &ToolManifestRow, attachments: Option<u64>) -> Value {
        let job = build_job_spec(
            "ns",
            "job-1",
            t,
            &inv(None),
            "kubeclaw-tool-token-job-1",
            &BTreeMap::new(),
            "10.96.0.53",
            "kubeclaw-coordinator:e2e",
            attachments,
            false,
            false,
        )
        .unwrap();
        serde_json::to_value(job).unwrap()
    }

    fn pod(v: &Value) -> &Value {
        &v["spec"]["template"]["spec"]
    }

    fn by_name<'a>(list: &'a Value, name: &str) -> &'a Value {
        list.as_array().unwrap().iter().find(|e| e["name"] == name).unwrap_or_else(|| panic!("no {name} in {list}"))
    }

    fn install_container() -> Value {
        json!({
            "name": "kubeclaw-exec-install",
            "image": "kubeclaw-coordinator:e2e",
            "command": ["/usr/local/bin/kubeclaw-exec"],
            "args": ["install", "/.kubeclaw/exec"],
            "securityContext": {
                "readOnlyRootFilesystem": true,
                "allowPrivilegeEscalation": false,
                "capabilities": {"drop": ["ALL"]}
            },
            "resources": {
                "requests": {"cpu": "200m", "memory": "128Mi"},
                "limits": {"cpu": "200m", "memory": "128Mi"}
            },
            "volumeMounts": [{"name": "kubeclaw-exec", "mountPath": "/.kubeclaw"}]
        })
    }

    #[test]
    fn an_exec_tool_gets_the_install_init_container_the_volume_the_mount_and_the_command() {
        let t = tool(Some(json!({"argv": ["/bin/true"]})), false);
        let v = spec(&t, None);
        let init = &pod(&v)["initContainers"];
        assert_eq!(init.as_array().unwrap().len(), 1);
        assert_eq!(init[0], install_container(), "the install container, field for field");

        assert_eq!(by_name(&pod(&v)["volumes"], "kubeclaw-exec"), &json!({"name": "kubeclaw-exec", "emptyDir": {"sizeLimit": "16Mi"}}));
        let tool_c = &pod(&v)["containers"][0];
        assert_eq!(tool_c["command"], json!(["/.kubeclaw/exec"]));
        assert_eq!(tool_c["args"], json!([]));
        assert_eq!(
            by_name(&tool_c["volumeMounts"], "kubeclaw-exec"),
            &json!({"name": "kubeclaw-exec", "mountPath": "/.kubeclaw", "readOnly": true})
        );
        // The same fixed requests == limits as the workspace init container (the pod's QoS class is unchanged).
        let ws = tool(None, true);
        let w = spec(&ws, Some(10));
        let ws_init = by_name(&pod(&w)["initContainers"], "kubeclaw-workspace-init");
        assert_eq!(init[0]["resources"], ws_init["resources"]);
        assert_eq!(init[0]["securityContext"], ws_init["securityContext"]);
        // An install container needs no stdin.
        assert!(init[0].get("stdin").is_none() && init[0].get("stdinOnce").is_none());
    }

    /// The exec Job is the wrapper Job plus exactly the documented additions.
    #[test]
    fn an_exec_job_differs_from_the_wrapper_job_only_by_the_documented_additions() {
        let mut expected = spec(&tool(None, false), None);
        let p = &mut expected["spec"]["template"]["spec"];
        p["initContainers"] = json!([install_container()]);
        p["volumes"].as_array_mut().unwrap().push(json!({"name": "kubeclaw-exec", "emptyDir": {"sizeLimit": "16Mi"}}));
        let c = &mut p["containers"][0];
        c["volumeMounts"].as_array_mut().unwrap().push(json!({"name": "kubeclaw-exec", "mountPath": "/.kubeclaw", "readOnly": true}));
        c["command"] = json!(["/.kubeclaw/exec"]);
        c["args"] = json!([]);
        assert_eq!(spec(&tool(Some(json!({"argv": ["/bin/true"]})), false), None), expected);
    }

    #[test]
    fn with_attachments_the_install_container_is_first_and_the_workspace_init_is_found_by_name() {
        let t = tool(Some(json!({"argv": ["/bin/true"]})), true);
        let v = spec(&t, Some(1024));
        let init = &pod(&v)["initContainers"];
        let names: Vec<&str> = init.as_array().unwrap().iter().map(|c| c["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["kubeclaw-exec-install", "kubeclaw-workspace-init"]);
        let ws = by_name(init, "kubeclaw-workspace-init");
        assert_eq!(ws["args"], json!(["unpack-workspace", "/workspace/turn-1/attachments"]));
        assert_eq!(ws["stdin"], json!(true), "the workspace init still takes the attach feed");
        assert!(ws.get("command").is_none(), "the workspace init keeps the image entrypoint");
        assert_eq!(init[0], install_container());
        // Both volumes, one workspace mount for the tool, the executor mount read-only.
        let vols: Vec<&str> = pod(&v)["volumes"].as_array().unwrap().iter().map(|c| c["name"].as_str().unwrap()).collect();
        assert!(vols.contains(&"kubeclaw-exec") && vols.contains(&"workspace"), "{vols:?}");
        let ws_mount = by_name(&pod(&v)["containers"][0]["volumeMounts"], "workspace");
        assert_eq!(ws_mount["mountPath"], "/workspace/turn-1");
    }

    #[test]
    fn a_wrapper_job_has_no_executor_pieces() {
        let v = spec(&tool(None, true), Some(1024));
        let s = v.to_string();
        assert!(!s.contains("kubeclaw-exec") && !s.contains(".kubeclaw"), "{s}");
        assert!(pod(&v)["containers"][0].get("command").is_none() && pod(&v)["containers"][0].get("args").is_none());
    }

    #[test]
    fn the_tool_container_is_fed_the_spec_for_an_exec_tool_and_the_invocation_otherwise() {
        let exec = tool(Some(json!({"argv": ["/bin/true"]})), false);
        let s = json!({"v": 1, "argv": ["/bin/true"], "stdin": "", "cwd": "/tmp", "timeout_ms": 25000, "output_max_bytes": 262144});
        assert_eq!(serde_json::from_slice::<Value>(&stdin_document(&exec, &inv(Some(s.clone()))).unwrap()).unwrap(), s);
        assert!(stdin_document(&exec, &inv(None)).is_err(), "an exec tool without its spec is never fed the invocation");
        let wrapper = tool(None, false);
        let doc = serde_json::from_slice::<Value>(&stdin_document(&wrapper, &inv(None)).unwrap()).unwrap();
        assert_eq!(doc, json!({"tool": "x_tool", "arguments": {"a": 1}, "turn_id": "turn-1", "workspace": "/workspace/turn-1"}));
        // Even a stray spec never changes a wrapper's document.
        assert_eq!(stdin_document(&wrapper, &inv(Some(s))).unwrap(), serde_json::to_vec(&inv(None)).unwrap());
    }

    fn pod_with(init: Value) -> Pod {
        serde_json::from_value(json!({"metadata": {"name": "p1"}, "status": {"phase": "Pending", "initContainerStatuses": [init]}})).unwrap()
    }

    fn status(name: &str, state: Value) -> Value {
        json!({"name": name, "image": "i", "imageID": "", "ready": false, "restartCount": 0, "state": state})
    }

    #[test]
    fn install_failures_are_read_by_container_name() {
        const STARTED: &str = "2026-11-26T10:00:00Z";
        let n = "kubeclaw-exec-install";
        let reason = |state: Value| install_failure(&pod_with(status(n, state)));
        assert_eq!(reason(json!({"terminated": {"exitCode": 1, "reason": "Error", "startedAt": STARTED}})).as_deref(), Some("Error, exit code 1"));
        assert_eq!(reason(json!({"terminated": {"exitCode": 128, "startedAt": STARTED}})).as_deref(), Some("exit code 128"));
        for w in ["InvalidImageName", "CreateContainerError", "CreateContainerConfigError", "RunContainerError"] {
            assert_eq!(reason(json!({"waiting": {"reason": w}})).as_deref(), Some(w));
        }
        // The kubelet retries pulls; the call times out as for any image.
        for w in ["ErrImagePull", "ImagePullBackOff"] {
            assert_eq!(reason(json!({"waiting": {"reason": w}})), None, "{w}");
        }
        // Killed at the Job deadline before it ever started (synthetic terminated state, no startedAt): not an install failure.
        assert_eq!(
            reason(json!({"terminated": {"exitCode": 137, "reason": "ContainerStatusUnknown", "message": "The container could not be located when the pod was terminated"}})),
            None
        );
        assert_eq!(reason(json!({"terminated": {"exitCode": 0, "reason": "Completed"}})), None, "success is not a failure");
        assert_eq!(reason(json!({"waiting": {"reason": "PodInitializing"}})), None);
        assert_eq!(reason(json!({"running": {}})), None);
        // A failing workspace init is not an install failure.
        let ws = pod_with(status("kubeclaw-workspace-init", json!({"terminated": {"exitCode": 1, "reason": "Error"}})));
        assert_eq!(install_failure(&ws), None);
    }

    #[test]
    fn a_failed_install_ends_the_pod_wait_and_reads_as_tool_exited_1() {
        let failed = pod_with(status("kubeclaw-exec-install", json!({"terminated": {"exitCode": 1, "reason": "Error", "startedAt": "2026-11-26T10:00:00Z"}})));
        match classify_pod_wait(&failed, "kubeclaw-workspace-init").unwrap() {
            Some(PodWait::InstallFailed(r)) => assert_eq!(r, "Error, exit code 1"),
            _ => panic!("an install failure must end the wait"),
        }
        // Killed before it ever started (deadline): keep waiting, so `run()`'s own timeout reports it.
        let never = pod_with(status("kubeclaw-exec-install", json!({"terminated": {"exitCode": 137, "reason": "ContainerStatusUnknown"}})));
        assert!(classify_pod_wait(&never, "kubeclaw-workspace-init").unwrap().is_none());

        // Ordering: the install failure wins over a failing workspace init (the install runs first)...
        let both: Pod = serde_json::from_value(json!({"metadata": {"name": "p1"}, "status": {"phase": "Pending", "initContainerStatuses": [
            status("kubeclaw-exec-install", json!({"terminated": {"exitCode": 1, "reason": "Error", "startedAt": "2026-11-26T10:00:00Z"}})),
            status("kubeclaw-workspace-init", json!({"terminated": {"exitCode": 2, "reason": "Error", "startedAt": "2026-11-26T10:00:00Z"}})),
        ]}})).unwrap();
        assert!(matches!(classify_pod_wait(&both, "kubeclaw-workspace-init").unwrap(), Some(PodWait::InstallFailed(_))));
        // ...and a workspace-init failure alone is still InitFailedAfterFeed.
        let ws_only: Pod = serde_json::from_value(json!({"metadata": {"name": "p1"}, "status": {"phase": "Pending", "initContainerStatuses": [
            status("kubeclaw-exec-install", json!({"terminated": {"exitCode": 0, "reason": "Completed", "startedAt": "2026-11-26T10:00:00Z"}})),
            status("kubeclaw-workspace-init", json!({"terminated": {"exitCode": 2, "reason": "Error", "startedAt": "2026-11-26T10:00:00Z"}})),
        ]}})).unwrap();
        assert!(matches!(classify_pod_wait(&ws_only, "kubeclaw-workspace-init").unwrap(), Some(PodWait::InitFailedAfterFeed { exit_code: 2, .. })));
        // An install failure with the main container already running: the running container wins (the check order).
        let running: Pod = serde_json::from_value(json!({"metadata": {"name": "p1"}, "status": {"phase": "Running",
            "initContainerStatuses": [status("kubeclaw-exec-install", json!({"terminated": {"exitCode": 1, "reason": "Error", "startedAt": "2026-11-26T10:00:00Z"}}))],
            "containerStatuses": [{"name": "tool", "image": "i", "imageID": "", "ready": true, "restartCount": 0, "started": true, "state": {"running": {"startedAt": "2026-11-26T10:00:01Z"}}}]
        }})).unwrap();
        assert!(matches!(classify_pod_wait(&running, "kubeclaw-workspace-init").unwrap(), Some(PodWait::Running(_))));
        let ok = pod_with(status("kubeclaw-exec-install", json!({"terminated": {"exitCode": 0, "reason": "Completed"}})));
        assert!(classify_pod_wait(&ok, "kubeclaw-workspace-init").unwrap().is_none(), "a finished install keeps the wait going");

        let t = tool(Some(json!({"argv": ["/bin/true"]})), false);
        let result = install_failed("job-1", &t, &inv(None), "ErrImagePull");
        let content = crate::turn::job_result_to_content(result.clone());
        assert_eq!(
            content["content"][0]["text"],
            "tool exited 1: the command-template executor could not be installed (ErrImagePull)"
        );
        assert_eq!(content["isError"], true);
        assert!(matches!(&result, JobResult::Error { exit_code: 1, .. }));
        assert_eq!(crate::turn::failure::from_job_result(&result), Some(crate::turn::failure::FailureCode::ToolUnavailable));
    }
}

/// C1: the Job is created FIRST and the token Secret second, owned by the Job (so the TTL controller reaps both).
#[cfg(test)]
mod job_then_secret_tests {
    use super::*;
    use crate::jobs::k8s::background::background_tests::{path_of, route_client, runner, status_json, Seen, pod_owner};
    use crate::jobs::{JobResult, ToolInvocation, ToolManifestRow};
    use serde_json::{json, Value};

    const JOB_ID: u128 = 0x91;

    fn row(needs_workspace: bool) -> ToolManifestRow {
        serde_json::from_value(json!({
            "name": "owned", "image": "example.com/x@sha256:1111111111111111111111111111111111111111111111111111111111111111",
            "description": "d", "args_json_schema": {}, "credentials": [], "resources": {}, "timeout_seconds": 30,
            "needs_workspace": needs_workspace
        }))
        .unwrap()
    }

    fn inv() -> ToolInvocation {
        ToolInvocation {
            exec_spec: None,
            mounts: Vec::new(),
            job_id: Some(uuid::Uuid::from_u128(JOB_ID)),
            tool: "owned".into(),
            arguments: json!({}),
            turn_id: "turn-00000001".into(),
            workspace: "/workspace/turn-00000001".into(),
            scope: kubeclaw_broker::ScopeClaim::Unscoped,
            egress_admitted: None,
        }
    }

    fn job_name_of(t: &ToolManifestRow) -> String {
        tool_job_name(&t.name, "turn-00000001", uuid::Uuid::from_u128(JOB_ID))
    }

    /// Job POST `job_status`/Secret POST `secret_status`; every pod list after the recorder's first fails so the attempt ends right after the creates.
    /// A `job_status` of 200 answers the Job create WITHOUT a uid (a response the Secret's ownerReference cannot be built from).
    fn client_with(job_status: u16, secret_status: u16) -> (kube::Client, Seen) {
        // The first pod list is the address recorder's and finds an addressed pod; later lists fail.
        let lists = std::sync::atomic::AtomicUsize::new(0);
        route_client(move |method, path, body| match (method, path_of(path)) {
            ("GET", p) if p.ends_with("/pods") && lists.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 => (
                200,
                json!({"apiVersion": "v1", "kind": "PodList", "metadata": {}, "items": [
                    {"metadata": {"name": "p1", "uid": "pod-uid-1", "ownerReferences": [pod_owner()]},
                     "status": {"phase": "Pending", "podIP": "10.1.2.3"}}]})
                .to_string(),
            ),
            ("POST", p) if p.ends_with("/jobs") => {
                if job_status == 200 {
                    (200, String::from_utf8_lossy(body).to_string())
                } else if job_status == 201 {
                    let mut j: Value = serde_json::from_slice(body).unwrap();
                    j["metadata"]["uid"] = json!("job-uid-1");
                    (201, j.to_string())
                } else {
                    (job_status, status_json(job_status))
                }
            }
            ("POST", p) if p.ends_with("/secrets") => {
                if secret_status == 201 {
                    (201, String::from_utf8_lossy(body).to_string())
                } else {
                    (secret_status, status_json(secret_status))
                }
            }
            ("DELETE", _) => (200, "{}".to_string()),
            _ => (500, status_json(500)),
        })
    }

    async fn attempt(client: kube::Client, t: &ToolManifestRow) -> JobResult {
        runner(client)
            .attempt(t, &inv(), &PrincipalId(uuid::Uuid::new_v4()), &[], None, None)
            .await
            .expect("a create failure fails only the tool call")
    }

    /// (method, path) of every request once the guard's detached reap has issued `min_deletes` DELETEs (polled up to a
    /// deadline, not a fixed sleep); with 0 it only lets a stray delete show up for a short settle time.
    async fn requests(seen: &Seen, min_deletes: usize) -> Vec<(String, String)> {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        if min_deletes == 0 {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        loop {
            let reqs: Vec<(String, String)> =
                seen.lock().unwrap().iter().map(|(m, p, _)| (m.clone(), path_of(p).to_string())).collect();
            let n = reqs.iter().filter(|(m, _)| m == "DELETE").count();
            if n >= min_deletes || std::time::Instant::now() > deadline {
                return reqs;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn deletes(reqs: &[(String, String)]) -> Vec<&str> {
        reqs.iter().filter(|(m, _)| m == "DELETE").map(|(_, p)| p.as_str()).collect()
    }

    #[tokio::test]
    async fn the_job_is_created_before_its_secret_and_owns_it() {
        let t = row(false);
        let (client, seen) = client_with(201, 201);
        let _ = attempt(client, &t).await;
        let reqs = requests(&seen, 0).await;
        assert_eq!(reqs[0], ("POST".into(), "/apis/batch/v1/namespaces/kubeclaw/jobs".into()));
        assert_eq!(reqs[1], ("POST".into(), "/api/v1/namespaces/kubeclaw/secrets".into()));
        let seen = seen.lock().unwrap();
        let secret: Value = serde_json::from_slice(&seen[1].2).unwrap();
        assert_eq!(
            secret["metadata"]["ownerReferences"],
            json!([{"apiVersion": "batch/v1", "kind": "Job", "name": job_name_of(&t), "uid": "job-uid-1", "controller": false}])
        );
        assert!(secret["metadata"]["ownerReferences"][0].get("blockOwnerDeletion").is_none());
        assert!(secret["stringData"]["token"].is_string());
    }

    #[tokio::test]
    async fn a_job_create_failure_creates_no_secret() {
        let t = row(false);
        let (client, seen) = client_with(500, 201);
        assert!(matches!(attempt(client, &t).await, JobResult::Error { .. }));
        let reqs = requests(&seen, 1).await;
        assert!(!reqs.iter().any(|(m, p)| m == "POST" && p.ends_with("/secrets")), "{reqs:?}");
        // The create may have landed despite the error: the armed guard reaps the deterministic name (404 if not).
        let d = deletes(&reqs);
        assert_eq!(d.len(), 1, "{reqs:?}");
        assert!(d[0].ends_with(&format!("/jobs/{}", job_name_of(&t))), "{d:?}");
    }

    #[tokio::test]
    async fn a_secret_create_failure_deletes_the_job() {
        let t = row(false);
        let (client, seen) = client_with(201, 500);
        assert!(matches!(attempt(client, &t).await, JobResult::Error { .. }));
        let reqs = requests(&seen, 2).await;
        let d = deletes(&reqs);
        assert!(d.iter().any(|p| p.ends_with(&format!("/jobs/{}", job_name_of(&t)))), "our Job is deleted: {d:?}");
        assert!(d.iter().any(|p| p.contains("/secrets/")), "the possibly-landed Secret is reaped too: {d:?}");
    }

    #[tokio::test]
    async fn a_secret_conflict_still_deletes_our_job() {
        let t = row(false);
        let (client, seen) = client_with(201, 409);
        assert!(matches!(attempt(client, &t).await, JobResult::Error { .. }));
        let reqs = requests(&seen, 1).await;
        let d = deletes(&reqs);
        assert!(d.iter().any(|p| p.ends_with(&format!("/jobs/{}", job_name_of(&t)))), "our Job is deleted: {d:?}");
        assert!(!d.iter().any(|p| p.contains("/secrets/")), "the existing Secret is not ours: {d:?}");
    }

    #[tokio::test]
    async fn a_job_conflict_deletes_nothing() {
        let t = row(false);
        let (client, seen) = client_with(409, 201);
        assert!(matches!(attempt(client, &t).await, JobResult::Error { .. }));
        let reqs = requests(&seen, 0).await;
        assert!(deletes(&reqs).is_empty(), "an earlier call's Job is never deleted: {reqs:?}");
        assert!(!reqs.iter().any(|(m, p)| m == "POST" && p.ends_with("/secrets")), "{reqs:?}");
    }

    /// The fail-closed branch of the ownerReference: a Job create answer without a uid creates no Secret and the Job is
    /// deleted (never a token Secret that nothing owns).
    #[tokio::test]
    async fn a_job_create_response_without_a_uid_creates_no_secret_and_deletes_the_job() {
        let t = row(false);
        let (client, seen) = client_with(200, 201);
        assert!(matches!(attempt(client, &t).await, JobResult::Error { .. }));
        let reqs = requests(&seen, 1).await;
        assert!(!reqs.iter().any(|(m, p)| m == "POST" && p.ends_with("/secrets")), "{reqs:?}");
        assert!(deletes(&reqs).iter().any(|p| p.ends_with(&format!("/jobs/{}", job_name_of(&t)))), "{reqs:?}");
    }

    /// V7 on the new path: a managed-mount Job whose Secret create fails is deleted with FOREGROUND propagation, and the
    /// Secret with Background.
    #[tokio::test]
    async fn a_secret_failure_deletes_a_managed_mount_job_with_foreground_propagation() {
        let t = row(false);
        let id = uuid::Uuid::from_u128(5);
        let mut i = inv();
        i.mounts = vec![crate::jobs::VolumeMount {
            claim: crate::jobs::volume_pvc_name(id),
            path: "/data".into(),
            read_only: false,
            volume_id: Some(id),
        }];
        let (client, seen) = client_with(201, 500);
        let res = runner(client).attempt(&t, &i, &PrincipalId(uuid::Uuid::new_v4()), &[], None, None).await.unwrap();
        assert!(matches!(res, JobResult::Error { .. }));
        let _ = requests(&seen, 2).await;
        let seen = seen.lock().unwrap();
        let policy = |needle: &str| -> Value {
            let d = seen
                .iter()
                .find(|(m, p, _)| m == "DELETE" && path_of(p).contains(needle))
                .unwrap_or_else(|| panic!("no DELETE of {needle}"));
            serde_json::from_slice::<Value>(&d.2).unwrap()["propagationPolicy"].clone()
        };
        assert_eq!(policy("/jobs/"), "Foreground");
        assert_eq!(policy("/secrets/"), "Background");
    }

    /// The pod waits for the Secret mount, so the token volume must stay required: with `optional` the container could
    /// start without its token.
    #[tokio::test]
    async fn the_token_secret_volume_is_not_optional() {
        let t = row(false);
        let (client, seen) = client_with(201, 201);
        let _ = attempt(client, &t).await;
        let job: Value = serde_json::from_slice(&seen.lock().unwrap()[0].2).unwrap();
        let vols = job["spec"]["template"]["spec"]["volumes"].as_array().unwrap();
        let token = vols.iter().find(|v| v["name"] == "token").expect("a token volume");
        assert!(token["secret"]["secretName"].is_string());
        assert!(token["secret"]["optional"].is_null(), "{token}");
    }

    /// A dropped `attempt` future (the outer `run()` timeout) while the Secret create hangs: the guard still reaps the Job
    /// and the Secret.
    #[tokio::test]
    async fn a_dropped_attempt_while_the_secret_create_hangs_reaps_the_job_and_the_secret() {
        let t = row(false);
        let seen: Seen = Seen::default();
        let seen_svc = seen.clone();
        let svc = tower::service_fn(move |req: http::Request<kube::client::Body>| {
            let seen = seen_svc.clone();
            async move {
                let method = req.method().to_string();
                let path = req.uri().path().to_string();
                let body = http_body_util::BodyExt::collect(req.into_body()).await.expect("body").to_bytes();
                seen.lock().unwrap().push((method.clone(), path.clone(), body.clone()));
                if method == "POST" && path.ends_with("/secrets") {
                    std::future::pending::<()>().await;
                }
                let text = if method == "POST" {
                    let mut j: Value = serde_json::from_slice(&body).unwrap();
                    j["metadata"]["uid"] = json!("job-uid-1");
                    j.to_string()
                } else {
                    "{}".to_string()
                };
                Ok::<_, std::convert::Infallible>(
                    http::Response::builder()
                        .status(if method == "POST" { 201 } else { 200 })
                        .header("content-type", "application/json")
                        .body(http_body_util::Full::new(bytes::Bytes::from(text)))
                        .unwrap(),
                )
            }
        });
        let client = kube::Client::new(svc, "kubeclaw".to_string());
        let r = runner(client);
        let p = PrincipalId(uuid::Uuid::new_v4());
        let i = inv();
        let out = tokio::time::timeout(Duration::from_millis(300), r.attempt(&t, &i, &p, &[], None, None)).await;
        assert!(out.is_err(), "the attempt was still waiting on the Secret create");
        let reqs = requests(&seen, 2).await;
        let d = deletes(&reqs);
        assert!(d.iter().any(|p| p.ends_with(&format!("/jobs/{}", job_name_of(&t)))), "Job reaped: {d:?}");
        assert!(d.iter().any(|p| p.contains("/secrets/")), "Secret reaped: {d:?}");
    }

    /// An attachment set of only zero-byte files still gets the init container and is fed (the feed path is the one
    /// that fails with the workspace text when the pod list fails); no attachments get neither.
    #[tokio::test]
    async fn zero_byte_attachments_still_get_the_init_container_and_are_fed() {
        let t = row(true);
        let empty = crate::jobs::WorkspaceAttachment { sha256: "s".into(), mime: "text/plain".into(), bytes: Vec::new() };
        let (client, seen) = client_with(201, 201);
        let res = runner(client)
            .attempt(&t, &inv(), &PrincipalId(uuid::Uuid::new_v4()), &[empty], None, None)
            .await
            .unwrap();
        assert_eq!(res, JobResult::Error { exit_code: 1, stderr_tail: crate::jobs::WORKSPACE_NOT_PREPARED.to_string() }, "fed");
        let job: Value = serde_json::from_slice(&seen.lock().unwrap()[0].2).unwrap();
        let inits = job["spec"]["template"]["spec"]["initContainers"].as_array().expect("an init container");
        assert_eq!(inits[0]["name"], super::super::WORKSPACE_INIT_CONTAINER_NAME);
        let vols = job["spec"]["template"]["spec"]["volumes"].as_array().unwrap();
        let ws = vols.iter().find(|v| v["name"] == "workspace").unwrap();
        assert_eq!(ws["emptyDir"]["sizeLimit"], "1048576");
        // Control: no attachments is not fed (the main-container failure text instead).
        let (client, _) = client_with(201, 201);
        let res = attempt(client, &t).await;
        assert_eq!(res, JobResult::Error { exit_code: 1, stderr_tail: "the tool could not be run".into() });
    }

    #[tokio::test]
    async fn the_workspace_is_sized_without_attachments() {
        let t = row(true);
        let (client, seen) = client_with(201, 201);
        let _ = attempt(client, &t).await;
        let seen = seen.lock().unwrap();
        let job: Value = serde_json::from_slice(&seen[0].2).unwrap();
        let vols = job["spec"]["template"]["spec"]["volumes"].as_array().unwrap();
        let ws = vols.iter().find(|v| v["name"] == "workspace").expect("a workspace volume");
        assert_eq!(ws["emptyDir"]["sizeLimit"], "1048576");
        assert!(job["spec"]["template"]["spec"]["initContainers"].is_null(), "nothing to unpack");
        assert_eq!(job["spec"]["ttlSecondsAfterFinished"], 300);
        assert_eq!(job["metadata"]["labels"]["kubeclaw.io/source"], "foreground");
    }
}

/// The foreground log cap (`KUBECLAW_TOOL_OUTPUT_MAX_BYTES`): the error mapping of `log_read_to_result` / `foreground_result`, and the
/// cap through the real `attempt` path against a local fake apiserver (REST routes plus one attach websocket).
#[cfg(test)]
mod foreground_cap_tests {
    use super::*;
    use crate::jobs::{JobResult, SandboxJob, SandboxNetwork, ToolInvocation, ToolManifestRow};
    use crate::task::background_text::{TOOL_COULD_NOT_BE_RUN, TOOL_OUTPUT_TOO_LARGE};
    use crate::jobs::k8s::background::background_tests::pod_owner;
    use futures::StreamExt;
    use serde_json::{json, Value};
    use std::sync::{Arc, Mutex};
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpListener;

    fn api_err(code: u16) -> kube::Error {
        kube::Error::Api(kube::core::ErrorResponse {
            status: "Failure".into(),
            message: "m".into(),
            reason: "r".into(),
            code,
        })
    }

    fn utf8_err(raw: Vec<u8>) -> kube::Error {
        kube::Error::FromUtf8(String::from_utf8(raw).unwrap_err())
    }

    fn too_large(exit_code: i32) -> JobResult {
        JobResult::Error { exit_code, stderr_tail: TOOL_OUTPUT_TOO_LARGE.into() }
    }

    #[test]
    fn log_read_to_result_custom_limit() {
        // exactly the limit is fine, one byte more is too large, with the process's own exit code
        let ok = log_read_to_result(0, None, Ok(format!("{{\"p\":\"{}\"}}", "a".repeat(1000 - 8))), 1000).unwrap();
        assert!(matches!(ok, JobResult::Ok(_)), "{ok:?}");
        assert_eq!(log_read_to_result(0, None, Ok("x".repeat(1001)), 1000).unwrap(), too_large(0));
        assert_eq!(log_read_to_result(3, None, Ok("x".repeat(1001)), 1000).unwrap(), too_large(3));
        // a cut inside a multi-byte character reads as FromUtf8 with the raw bytes
        let mut raw = vec![b'x'; 1000];
        raw.push(0xC3);
        assert_eq!(log_read_to_result(0, None, Err(utf8_err(raw)), 1000).unwrap(), too_large(0));
        let mut short = vec![b'x'; 899];
        short.push(0xFF);
        assert_eq!(
            log_read_to_result(0, None, Err(utf8_err(short)), 1000).unwrap(),
            JobResult::Error { exit_code: 0, stderr_tail: TOOL_OUTPUT_NOT_UTF8.into() }
        );
        // a log gone with its pod is definitive; any other API error is an Err
        assert_eq!(
            log_read_to_result(0, None, Err(api_err(404)), 1000).unwrap(),
            JobResult::Error { exit_code: 1, stderr_tail: TOOL_COULD_NOT_BE_RUN.into() }
        );
        let e = log_read_to_result(0, None, Err(api_err(500)), 1000).unwrap_err();
        assert!(format!("{e:#}").contains("reading the tool Job's log"), "{e:#}");
    }

    #[test]
    fn log_read_to_result_multibyte_straddling_the_cut() {
        // 999 ASCII bytes then a 3-byte character, read with limit_bytes = limit + 1 = 1001: the cut keeps 2 of its 3 bytes
        let mut raw = vec![b'x'; 999];
        raw.extend_from_slice(&"\u{20AC}".as_bytes()[..2]);
        assert_eq!(raw.len(), 1001);
        assert_eq!(log_read_to_result(0, None, Err(utf8_err(raw)), 1000).unwrap(), too_large(0));
    }

    fn exited(code: i32) -> PodExit {
        PodExit::Exited { exit_code: code, reason: Some("Completed".into()) }
    }

    #[test]
    fn foreground_result_exited_maps_through_log_read() {
        let ok = foreground_result(exited(0), Ok(r#"{"a":1}"#.into()), 1000).unwrap();
        assert_eq!(ok, interpret_pod_exit(exited(0), r#"{"a":1}"#));
        assert_eq!(foreground_result(exited(0), Ok("x".repeat(1001)), 1000).unwrap(), too_large(0));
        assert!(foreground_result(exited(0), Err(api_err(503)), 1000).is_err());
    }

    #[test]
    fn foreground_result_oom_kill_wins_over_the_read() {
        use crate::turn::failure::{from_job_result, FailureCode};
        let oom = || PodExit::Exited { exit_code: 137, reason: Some(OOM_KILLED_REASON.into()) };
        let reads = [
            Ok("x".repeat(1001)),
            Err(api_err(404)),
            Err(api_err(500)),
            Err(utf8_err({
                let mut v = vec![b'x'; 1000];
                v.push(0xC3);
                v
            })),
        ];
        for read in reads {
            let res = foreground_result(oom(), read, 1000).unwrap();
            let JobResult::Error { exit_code, stderr_tail } = &res else { panic!("{res:?}") };
            assert_eq!(*exit_code, 137);
            assert!(stderr_tail.contains("killed: OOMKilled (exceeded its memory limit)"), "{stderr_tail}");
            assert!(!stderr_tail.contains(TOOL_OUTPUT_TOO_LARGE), "{stderr_tail}");
            assert_eq!(from_job_result(&res), Some(FailureCode::ToolResourceLimit));
        }
    }

    #[test]
    fn foreground_result_oom_keeps_its_tail_and_exit_zero_is_not_an_oom() {
        let oom = || PodExit::Exited { exit_code: 137, reason: Some(OOM_KILLED_REASON.into()) };
        let JobResult::Error { stderr_tail, .. } = foreground_result(oom(), Ok("last words".into()), 1000).unwrap() else {
            panic!("error")
        };
        assert!(stderr_tail.contains("killed: OOMKilled") && stderr_tail.ends_with("last words"), "{stderr_tail}");
        // exit 0 carrying the reason keeps the normal path: a successful result, or the read's own mapping
        let zero = || PodExit::Exited { exit_code: 0, reason: Some(OOM_KILLED_REASON.into()) };
        assert!(matches!(foreground_result(zero(), Ok(r#"{"a":1}"#.into()), 1000).unwrap(), JobResult::Ok(_)));
        assert_eq!(foreground_result(zero(), Ok("x".repeat(1001)), 1000).unwrap(), too_large(0));
    }

    #[test]
    fn foreground_result_eviction_keeps_the_message() {
        let evicted = || PodExit::Evicted { exit_code: 137, message: "Usage of EmptyDir exceeds".into() };
        let reads = [
            Err(api_err(500)),
            Ok("x".repeat(1001)),
            Err(utf8_err({
                let mut v = vec![b'x'; 1000];
                v.push(0xC3);
                v
            })),
        ];
        for read in reads {
            let JobResult::Error { exit_code, stderr_tail } = foreground_result(evicted(), read, 1000).unwrap() else {
                panic!("an eviction is always an error");
            };
            assert_eq!(exit_code, 137);
            assert!(stderr_tail.starts_with(KILLED_EVICTED_PREFIX), "{stderr_tail}");
            assert!(stderr_tail.contains("Usage of EmptyDir exceeds"), "{stderr_tail}");
            assert!(!stderr_tail.contains(TOOL_OUTPUT_TOO_LARGE), "{stderr_tail}");
        }
        // a small log keeps its tail after the message
        let JobResult::Error { stderr_tail, .. } = foreground_result(evicted(), Ok("last words".into()), 1000).unwrap() else {
            panic!("error")
        };
        assert!(stderr_tail.starts_with(KILLED_EVICTED_PREFIX) && stderr_tail.ends_with("last words"), "{stderr_tail}");
    }

    // ----- a fake apiserver over TCP: REST routes plus the attach websocket -----

    type Seen = Arc<Mutex<Vec<(String, String)>>>;
    type Handler = Arc<dyn Fn(&str, &str) -> (u16, String) + Send + Sync>;

    async fn serve_connection(
        mut tcp: tokio::net::TcpStream,
        handler: Handler,
        seen: Seen,
    ) {
        let mut peeked = vec![0u8; 16 * 1024];
        let mut tries = 0;
        let head_len = loop {
            let n = tcp.peek(&mut peeked).await.unwrap_or(0);
            tries += 1;
            if n == 0 || tries > 5000 {
                return;
            }
            if let Some(i) = peeked[..n].windows(4).position(|w| w == b"\r\n\r\n") {
                break i + 4;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        };
        let head = String::from_utf8_lossy(&peeked[..head_len]).to_string();
        let mut first = head.lines().next().unwrap_or_default().split(' ');
        let (method, path) = (first.next().unwrap_or_default().to_string(), first.next().unwrap_or_default().to_string());
        seen.lock().unwrap().push((method.clone(), path.clone()));
        if head.to_ascii_lowercase().contains("upgrade: websocket") {
            // the handshake callback's Err type is the library's, not ours
            #[allow(clippy::result_large_err)]
            let mut ws = tokio_tungstenite::accept_hdr_async(
                tcp,
                |_: &tokio_tungstenite::tungstenite::handshake::server::Request,
                 mut resp: tokio_tungstenite::tungstenite::handshake::server::Response| {
                    resp.headers_mut().insert("sec-websocket-protocol", "v4.channel.k8s.io".parse().unwrap());
                    Ok(resp)
                },
            )
            .await
            .expect("ws upgrade");
            while let Some(Ok(_)) = ws.next().await {}
            return;
        }
        let mut head_bytes = vec![0u8; head_len];
        tcp.read_exact(&mut head_bytes).await.unwrap();
        let len = head
            .lines()
            .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0)))
            .unwrap_or(0);
        let mut body = vec![0u8; len];
        tcp.read_exact(&mut body).await.unwrap();
        let (status, text) = if method == "POST" {
            // The apiserver assigns a Job its uid on create (the token Secret's ownerReference needs it).
            let echoed = match serde_json::from_slice::<Value>(&body) {
                Ok(mut v) if v["kind"] == "Job" => {
                    v["metadata"]["uid"] = json!("job-uid-1");
                    v.to_string()
                }
                _ => String::from_utf8_lossy(&body).to_string(),
            };
            (201, echoed)
        } else {
            handler(&method, &path)
        };
        let resp = format!(
            "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{text}",
            text.len()
        );
        use tokio::io::AsyncWriteExt as _;
        let _ = tcp.write_all(resp.as_bytes()).await;
        let _ = tcp.shutdown().await;
    }

    async fn fake_apiserver(
        handler: impl Fn(&str, &str) -> (u16, String) + Send + Sync + 'static,
    ) -> (kube::Client, Seen) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen: Seen = Arc::default();
        let handler: Handler = Arc::new(handler);
        let seen_task = seen.clone();
        tokio::spawn(async move {
            loop {
                let Ok((tcp, _)) = listener.accept().await else { return };
                tokio::spawn(serve_connection(tcp, handler.clone(), seen_task.clone()));
            }
        });
        let cfg = kube::Config::new(format!("http://127.0.0.1:{port}").parse().unwrap());
        (kube::Client::try_from(cfg).unwrap(), seen)
    }

    fn pod_body(phase: &str, state: Value) -> Value {
        json!({"metadata": {"name": "p1", "uid": "pod-uid-1", "ownerReferences": [pod_owner()]}, "status": {"phase": phase, "podIP": "10.1.2.3", "containerStatuses": [
            {"name": "tool", "ready": false, "restartCount": 0, "image": "i", "imageID": "", "state": state}]}})
    }

    /// Routes for a tool pod that runs, terminates with exit 0 and has `log` as its log (or `log_status` instead).
    fn pod_routes(log_status: u16, log: String) -> impl Fn(&str, &str) -> (u16, String) + Send + Sync + 'static {
        move |method, path| {
            let p = path.split('?').next().unwrap();
            match (method, p) {
                ("GET", p) if p.ends_with("/pods") => (
                    200,
                    json!({"apiVersion": "v1", "kind": "PodList", "metadata": {}, "items": [
                        pod_body("Running", json!({"running": {"startedAt": "2026-10-07T00:00:00Z"}}))]})
                    .to_string(),
                ),
                ("GET", p) if p.ends_with("/pods/p1") => (
                    200,
                    pod_body(
                        "Succeeded",
                        json!({"terminated": {"exitCode": 0, "reason": "Completed",
                            "startedAt": "2026-10-07T00:00:00Z", "finishedAt": "2026-10-07T00:00:01Z"}}),
                    )
                    .to_string(),
                ),
                ("GET", p) if p.ends_with("/pods/p1/log") => (log_status, log.clone()),
                ("GET", p) if p.ends_with("/events") => {
                    (200, json!({"apiVersion": "v1", "kind": "EventList", "metadata": {}, "items": []}).to_string())
                }
                ("GET", p) if p.ends_with("/networkpolicies/kubeclaw-sandbox-deny") => (
                    200,
                    json!({"apiVersion": "networking.k8s.io/v1", "kind": "NetworkPolicy",
                        "metadata": {"name": "kubeclaw-sandbox-deny"}, "spec": {"podSelector": {}}})
                    .to_string(),
                ),
                ("DELETE", _) => (200, json!({"kind": "Status", "apiVersion": "v1", "status": "Success"}).to_string()),
                _ => (404, json!({"kind": "Status", "apiVersion": "v1", "metadata": {}, "status": "Failure",
                    "message": "x", "reason": "NotFound", "code": 404})
                .to_string()),
            }
        }
    }

    fn wrapper_tool() -> ToolManifestRow {
        ToolManifestRow {
            sandbox: None,
            volumes: Vec::new(),
            requires_approval: false,
            parallel_safe: false,
            user_services: false,
            uses: Default::default(),
            name: "http_get".to_string(),
            image: "example.com/tool@sha256:5555555555555555555555555555555555555555555555555555555555555555".to_string(),
            description: "fetches a URL".to_string(),
            args_json_schema: json!({}),
            credentials: vec![],
            resources: json!({}),
            timeout_seconds: 30,
            needs_workspace: false,
            identity_claims: None,
            background_deadline_seconds: None,
            background_reporting: false,
            scratch_mib: None,
            run_as: None,
            shm_mib: None,
            exec: None,
            network: None,
        }
    }

    fn exec_tool() -> ToolManifestRow {
        let mut t = wrapper_tool();
        t.name = "x_tool".into();
        t.exec = Some(json!({"argv": ["/bin/true"]}));
        t
    }

    fn sandbox_tool() -> ToolManifestRow {
        let mut t = exec_tool();
        t.name = "sandbox-box".into();
        t.sandbox = Some(SandboxJob {
            name: "box".into(),
            network: SandboxNetwork::None,
            egress_name: "sandbox:box".into(),
            runtime_class: None,
            work_mib: 64,
        });
        t
    }

    fn invocation(tool: &str, job_id: Option<uuid::Uuid>) -> ToolInvocation {
        ToolInvocation {
            exec_spec: Some(json!({"v": 1, "argv": ["/bin/true"], "stdin": "", "cwd": "/tmp", "timeout_ms": 25000, "output_max_bytes": 262144})),
            mounts: Vec::new(),
            job_id,
            tool: tool.to_string(),
            arguments: json!({}),
            turn_id: "turn-00000001".to_string(),
            workspace: "/workspace/turn-00000001".to_string(),
            scope: kubeclaw_broker::ScopeClaim::Unscoped,
            egress_admitted: None,
        }
    }

    fn runner(client: kube::Client, cap: usize) -> K8sJobRunner {
        K8sJobRunner::new(
            client,
            "kubeclaw".into(),
            KeyRing::generate("k1"),
            Catalog::default(),
            "10.96.0.53".into(),
            "kubeclaw-coordinator:test".into(),
        )
        .with_job_registry(crate::jobs::k8s::pod_record::fake::FakeRegistry::arc())
        .with_tool_output_max_bytes(cap)
    }

    async fn run(tool: &ToolManifestRow, status: u16, log: String, cap: usize) -> (JobResult, Seen) {
        run_with(tool, Some(uuid::Uuid::from_u128(0x77)), status, log, cap).await
    }

    async fn run_with(tool: &ToolManifestRow, job_id: Option<uuid::Uuid>, status: u16, log: String, cap: usize) -> (JobResult, Seen) {
        let (client, seen) = fake_apiserver(pod_routes(status, log)).await;
        let res = tokio::time::timeout(
            Duration::from_secs(30),
            runner(client, cap).attempt(tool, &invocation(&tool.name, job_id), &PrincipalId(uuid::Uuid::new_v4()), &[], None, None),
        )
        .await
        .expect("the attempt hung")
        .expect("a log read problem fails only the tool call, never the turn");
        (res, seen)
    }

    fn log_request(seen: &Seen) -> String {
        let s = seen.lock().unwrap();
        let (_, path) = s.iter().find(|(m, p)| m == "GET" && p.split('?').next().unwrap().ends_with("/log")).expect("a log read");
        path.clone()
    }

    #[tokio::test]
    async fn foreground_cap_wrapper_job() {
        let (res, seen) = run(&wrapper_tool(), 200, "x".repeat(1025), 1024).await;
        assert_eq!(res, too_large(0));
        assert_eq!(crate::turn::failure::from_job_result(&res), Some(crate::turn::failure::FailureCode::ToolUnavailable));
        let q = log_request(&seen);
        assert!(q.contains(&format!("container={}", super::super::TOOL_CONTAINER_NAME)), "{q}");
        assert!(q.contains("limitBytes=1025"), "{q}");
        // positive control: exactly the cap is the tool's own result
        let (res, _) = run(&wrapper_tool(), 200, format!(r#"{{"p":"{}"}}"#, "a".repeat(1024 - 8)), 1024).await;
        assert!(matches!(res, JobResult::Ok(_)), "{res:?}");
        // a transient read failure fails only this call, with the opaque text of the wait-for-exit failure
        let (res, _) = run(&wrapper_tool(), 503, "{}".into(), 1024).await;
        assert_eq!(res, JobResult::Error { exit_code: 1, stderr_tail: "the tool could not be run".into() });
        // a log gone with its pod
        let (res, _) = run(&wrapper_tool(), 404, "{}".into(), 1024).await;
        assert_eq!(res, JobResult::Error { exit_code: 1, stderr_tail: TOOL_COULD_NOT_BE_RUN.into() });
    }

    #[tokio::test]
    async fn foreground_cap_exec_and_sandbox_share_run_and_collect() {
        for t in [exec_tool(), sandbox_tool()] {
            let (res, seen) = run(&t, 200, "x".repeat(1025), 1024).await;
            assert_eq!(res, too_large(0), "{}", t.name);
            assert!(log_request(&seen).contains("limitBytes=1025"), "{}", t.name);
        }
    }

    /// A `network: none` sandbox has no token and no registry row, so a runner without a registry still starts it and
    /// never lists pods for an address.
    #[tokio::test]
    async fn a_network_none_sandbox_needs_no_registry() {
        let (client, seen) = fake_apiserver(pod_routes(200, "x".to_string())).await;
        let bare = K8sJobRunner::new(
            client,
            "kubeclaw".into(),
            KeyRing::generate("k1"),
            Catalog::default(),
            "10.96.0.53".into(),
            "kubeclaw-coordinator:test".into(),
        );
        let t = sandbox_tool();
        let res = tokio::time::timeout(
            Duration::from_secs(30),
            bare.attempt(&t, &invocation(&t.name, None), &PrincipalId(uuid::Uuid::new_v4()), &[], None, None),
        )
        .await
        .expect("the attempt hung")
        .unwrap();
        assert_ne!(res, JobResult::Error { exit_code: 1, stderr_tail: "the tool could not be run".into() }, "not refused");
        let seen = seen.lock().unwrap();
        assert!(seen.iter().any(|(m, p)| m == "POST" && p.split('?').next().unwrap().ends_with("/jobs")), "{seen:?}");
    }

    /// A `network: none` sandbox has no token, so the Job is created and no Secret ever is, and it needs no registered id.
    #[tokio::test]
    async fn a_network_none_sandbox_still_starts_without_registration() {
        let (_, seen) = run_with(&sandbox_tool(), None, 200, "x".to_string(), 1024).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        let seen = seen.lock().unwrap();
        let post = |what: &str| seen.iter().any(|(m, p)| m == "POST" && p.split('?').next().unwrap().ends_with(what));
        assert!(post("/jobs"), "{seen:?}");
        assert!(!post("/secrets"), "no Secret: {seen:?}");
    }
}
