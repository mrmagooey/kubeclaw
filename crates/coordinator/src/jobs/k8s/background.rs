//! Background tool Jobs: start, observe, feed and delete (`run_inner` and the background lifecycle).

use super::*;

impl K8sJobRunner {
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn run_inner(
        &self,
        tool: &ToolManifestRow,
        inv: &ToolInvocation,
        principal: &PrincipalId,
        attachments: &[WorkspaceAttachment],
        delegation: Option<&str>,
        identity: Option<&str>,
        services: &ServiceGrant,
    ) -> anyhow::Result<JobResult> {
        // V7: the caller needs the Job's name to run the release barrier, so a managed mount without a `job_id` is refused
        // before anything is created.
        if inv.mounts.iter().any(|m| m.volume_id.is_some()) && inv.job_id.is_none() {
            return Ok(tool_job_failed(
                &job_name(&tool.name, &inv.turn_id, "none"),
                tool,
                inv,
                anyhow::anyhow!("a call with managed volume mounts must carry a job_id"),
            ));
        }
        let overall = timeout(
            Duration::from_secs(tool.timeout_seconds as u64) + TIMEOUT_SLACK,
            self.attempt_with(
                tool,
                inv,
                principal,
                attachments,
                delegation,
                identity,
                services,
            ),
        )
        .await;
        match overall {
            Ok(inner) => inner,
            Err(_) => Ok(JobResult::Timeout),
        }
    }

    pub(super) async fn start_bg(&self, req: &BackgroundStart) -> anyhow::Result<StartOutcome> {
        let (tool, inv) = (&req.tool, &req.inv);
        let task_id = req.task.0.to_string();
        let name = bg_job_name(req.task);
        let secret_name = bg_secret_name(req.task);
        let fail = |e: anyhow::Error| -> anyhow::Result<StartOutcome> {
            Ok(StartOutcome::Failed(tool_job_failed(&name, tool, inv, e)))
        };
        if let Err(e) = crate::jobs::check_sandbox_row(tool, &req.services) {
            return Ok(StartOutcome::Failed(sandbox_refused(&name, tool, inv, e, crate::jobs::SANDBOX_REFUSED)));
        }
        if sandbox_no_network(tool) && !self.sandbox_network_ready().await {
            tracing::error!(tool = %tool.name, "sandbox network policy missing; refusing a network: none sandbox Job");
            return Ok(StartOutcome::Failed(sandbox_refused(
                &name,
                tool,
                inv,
                anyhow::anyhow!("the sandbox network policy is not ready"),
                crate::jobs::SANDBOX_POLICY_MISSING,
            )));
        }
        let base_url_envs = match self.resolved_envs(tool, &req.services) {
            Ok(e) => e,
            Err(e) => return fail(e),
        };
        // Ensures the task's network policies before any Secret or Job exists; a refusal here starts nothing.
        let profiles = self.egress.snapshot();
        let egress = match self.egress_for_scope(&profiles, tool, &inv.scope, inv.egress_admitted.as_ref()).await {
            Ok(c) => c,
            Err(r) => return Ok(StartOutcome::Failed(egress_refusal_result(&name, tool, inv, r))),
        };
        // Never reached by a sandbox in practice (a sandbox call is never a background Job), but a `none` row mints nothing.
        let no_token = sandbox_no_network(tool);
        if let Some(e) = self.token_job_refusal(no_token, Some(req.task.0)) {
            return fail(e);
        }
        let creds = if no_token {
            Vec::new()
        } else {
            match credential_ids_skipping(tool, &self.catalog, &req.services.service_ids) {
                Ok(c) => c,
                Err(e) => return fail(e),
            }
        };
        // The token lives deadline + 60 s (the pod's own `activeDeadlineSeconds` is the kill switch if the coordinator
        // is down); only its service descriptors are capped (`svc_exp`, 15 min), so catalog credentials keep working.
        let token = if no_token {
            None
        } else {
            match self.keyring.mint_job_with_services(
                req.task.0,
                &req.principal.0.to_string(),
                &creds,
                &token_pri(&req.principal, &req.services),
                &req.services.descriptors,
                background_token_ttl(req.deadline_seconds),
                &inv.scope,
            ) {
                Ok(t) => Some(t),
                Err(e) if crate::turn::scope_mint_oversize(&e) => {
                    tracing::error!(job = %name, tool = %tool.name, error = ?e, "a scoped background token is over the ceiling: the Job is not started");
                    crate::target_scope_metrics::record_scoped_refusal(crate::target_scope_metrics::ScopedRefusal::MintOversize);
                    return Ok(StartOutcome::Failed(JobResult::Error { exit_code: 1, stderr_tail: crate::turn::SCOPE_MINT_REFUSAL.to_string() }));
                }
                Err(e) => return fail(e),
            }
        };
        let total_bytes: u64 = req.attachments.iter().map(|a| a.bytes.len() as u64).sum();
        let bg = BackgroundSpec {
            task_id: task_id.clone(),
            deadline_seconds: req.deadline_seconds,
        };
        let job_spec = match build_job_spec_with(
            &self.namespace,
            &task_id,
            tool,
            inv,
            &secret_name,
            &base_url_envs,
            &self.dns_ip,
            &self.workspace_init_image,
            if req.attachments.is_empty() {
                WorkspaceSizing::None
            } else {
                WorkspaceSizing::Sized { bytes: total_bytes, unpack: true }
            },
            req.delegation.is_some(),
            req.identity.is_some(),
            Some(&bg),
            self.scratch_max_mib,
            self.shm_max_mib,
            proxy_for(&self.broker_proxy, &creds, &self.catalog),
            egress,
        ) {
            Ok(j) => j,
            Err(e) => return fail(e),
        };
        // Logged at spawn decision, before the Job is created.
        if let Some(p) = egress.profile() {
            tracing::info!("{}", crate::egress::spawn_line(&p.name, &tool.name, &tool.image, &name));
        }
        let jobs: Api<K8sJob> = Api::namespaced(self.client.clone(), &self.namespace);
        let secrets: Api<Secret> = Api::namespaced(self.client.clone(), &self.namespace);
        let pods: Api<Pod> = Api::namespaced(self.client.clone(), &self.namespace);
        // The Job FIRST: the Secret needs its uid for the ownerReference. The pod waits in ContainerCreating until the
        // Secret exists. NO JobCleanupGuard: a coordinator shutdown must not kill in-flight Jobs (D6). A refusal here
        // (P6: e.g. a tool name that is not a valid label value, 422) is a failed start, never an Err.
        let created = match jobs
            .create(&PostParams::default(), &job_spec)
            .await
            .context("creating background tool Job")
        {
            Ok(j) => j,
            Err(e) => return fail(e),
        };
        let Some(job_uid) = created.metadata.uid.clone() else {
            return fail(anyhow::anyhow!("the created Job has no uid"));
        };
        if let Some(token) = &token {
            let string_data =
                secret_string_data(token, req.delegation.as_deref(), req.identity.as_deref());
            let secret: Secret = match job_owned_secret_json(&self.namespace, &secret_name, &created, string_data)
                .and_then(|j| serde_json::from_value(j).map_err(Into::into))
            {
                Ok(s) => s,
                Err(e) => return fail(e),
            };
            if let Err(e) = secrets
                .create(&PostParams::default(), &secret)
                .await
                .context("creating background token Secret")
            {
                return fail(e); // the Job is left for the reaper (the row goes failed)
            }
            // Before anything is fed: a Job fed through env/args may call the broker at once, so this starts at the first
            // moment the pod can have an address.
            if let Err(e) = self.record_pod_address(&pods, &name, &job_uid, req.task.0).await {
                return fail(e);
            }
        }
        if !req.attachments.is_empty() {
            if let Some(failure) = self
                .feed_workspace(&pods, &name, &job_uid, tool, inv, &req.attachments)
                .await
            {
                return Ok(StartOutcome::Failed(failure));
            }
        }
        let pod_name = match self.wait_for_pod(&pods, &name, &job_uid).await {
            Ok(PodWait::Running(p)) => p,
            Ok(PodWait::InstallFailed(reason)) => {
                return Ok(StartOutcome::Failed(install_failed(&name, tool, inv, &reason)));
            }
            Ok(PodWait::InitFailedAfterFeed {
                pod_name,
                exit_code,
                reason,
            }) => {
                let log = self
                    .fetch_container_log(&pods, &pod_name, super::WORKSPACE_INIT_CONTAINER_NAME)
                    .await;
                return Ok(StartOutcome::Failed(interpret_completion(
                    exit_code,
                    reason.as_deref(),
                    &log,
                    &log,
                )));
            }
            Err(e) => return fail(e),
        };
        let payload = match stdin_document(tool, inv) {
            Ok(p) => p,
            Err(e) => return fail(e),
        };
        if let Err(e) = self
            .attach_and_feed_stdin(&pods, &pod_name, super::TOOL_CONTAINER_NAME, &payload)
            .await
        {
            return fail(e);
        }
        // ONLY after the stdin write (mutation 21): a crash before this PATCH fails a Job that may already have run
        // (the safe direction, risk 198).
        if let Err(e) = self.mark_fed(&name).await {
            return fail(e);
        }
        Ok(StartOutcome::Fed)
    }

    async fn mark_fed(&self, job_name: &str) -> anyhow::Result<()> {
        let jobs: Api<K8sJob> = Api::namespaced(self.client.clone(), &self.namespace);
        let patch = serde_json::json!({"metadata": {"annotations": {FED_ANNOTATION: "true"}}});
        jobs.patch(job_name, &PatchParams::default(), &Patch::Merge(&patch))
            .await
            .context("marking the Job fed")?;
        Ok(())
    }

    /// The pods the Job (by uid) controls; a pod that merely carries the label is ignored.
    pub(super) async fn pods_of(&self, job_name: &str, job_uid: &str) -> anyhow::Result<Vec<Pod>> {
        let pods: Api<Pod> = Api::namespaced(self.client.clone(), &self.namespace);
        let list = pods
            .list(&kube::api::ListParams::default().labels(&format!("job-name={job_name}")))
            .await?;
        Ok(super::pod_record::owned_pods(list.items, job_name, job_uid))
    }
}

/// Mock-apiserver helpers (`runner`, `route_client`, `path_of`, `status_json`, ...) borrowed by the sibling test modules
/// in `spec.rs`, `volumes.rs` and `warm.rs`.
#[cfg(test)]
pub(super) mod background_tests {
    use super::*;
    use crate::jobs::{BgObservation, JobResult, ToolInvocation, ToolManifestRow};
    use serde_json::{json, Value};
    use std::collections::BTreeMap;

    const TASK: &str = "0b0f6a52-1111-4222-8333-444455556666";

    fn tid() -> TaskId {
        TaskId(uuid::Uuid::parse_str(TASK).unwrap())
    }

    pub(in crate::jobs::k8s) fn tool() -> ToolManifestRow {
        ToolManifestRow {
            sandbox: None,
            volumes: Vec::new(),
        requires_approval: false,
        parallel_safe: false,
        user_services: false,
            uses: Default::default(),
            name: "scan_site".to_string(),
            image: "example.com/scan@sha256:1111111111111111111111111111111111111111111111111111111111111111".to_string(),
            description: "scans".to_string(),
            args_json_schema: json!({}),
            credentials: vec![],
            resources: json!({}),
            timeout_seconds: 30,
            needs_workspace: false,
            identity_claims: None,
            background_deadline_seconds: Some(14_400),
            background_reporting: false,
            scratch_mib: None,
            run_as: None,
            shm_mib: None,
            exec: None,
            network: None,
        }
    }

    pub(in crate::jobs::k8s) fn inv() -> ToolInvocation {
        ToolInvocation {
            exec_spec: None,
            mounts: Vec::new(),
            job_id: Some(uuid::Uuid::from_u128(0x5a5a)),
            tool: "scan_site".into(),
            arguments: json!({}),
            turn_id: "turn-1".into(),
            workspace: "/workspace/turn-1".into(),
            scope: kubeclaw_broker::ScopeClaim::Unscoped,
            egress_admitted: None,
        }
    }

    fn spec(bg: Option<&BackgroundSpec>) -> Value {
        let job = build_job_spec_with(
            "ns",
            TASK,
            &tool(),
            &inv(),
            &bg_secret_name(tid()),
            &BTreeMap::new(),
            "10.96.0.53",
            "kubeclaw-coordinator:e2e",
            WorkspaceSizing::None,
            false,
            false,
            bg,
            crate::config::DEFAULT_TOOL_SCRATCH_MAX_MIB,
            crate::config::DEFAULT_TOOL_SHM_MAX_MIB,
            None,
            EgressChoice::None,
        )
        .unwrap();
        serde_json::to_value(job).unwrap()
    }

    fn bgspec(d: u64) -> BackgroundSpec {
        BackgroundSpec {
            task_id: TASK.to_string(),
            deadline_seconds: d,
        }
    }

    #[test]
    fn the_job_spec_uses_the_effective_deadline_not_timeout_seconds() {
        let j = spec(Some(&bgspec(14_400)));
        assert_eq!(
            j["spec"]["activeDeadlineSeconds"], 14_400,
            "the effective deadline, NOT timeout_seconds (30)"
        );
        assert_eq!(j["spec"]["ttlSecondsAfterFinished"], 3600);
        assert_eq!(j["spec"]["backoffLimit"], 0);
        for d in [1u64, 604_800] {
            assert_eq!(
                spec(Some(&bgspec(d)))["spec"]["activeDeadlineSeconds"],
                d,
                "boundary {d}"
            );
        }
        // Positive control: the foreground spec uses timeout_seconds, the short foreground TTL and its own source label.
        let fg = spec(None);
        assert_eq!(fg["spec"]["activeDeadlineSeconds"], 30);
        assert_eq!(fg["spec"]["ttlSecondsAfterFinished"], 300);
        let mut want = fg["spec"]["template"]["metadata"]["labels"].clone();
        want["kubeclaw.io/source"] = json!("foreground");
        assert_eq!(fg["metadata"]["labels"], want, "the Job's labels are the pod template's plus its source");
        assert_eq!(fg["metadata"]["labels"]["kubeclaw.io/tool"], "scan_site");
    }

    #[tokio::test]
    async fn both_runner_paths_clamp_with_the_runner_ceiling() {
        // Foreground (`attempt`) and background (`start_background`) both build the Job with the runner's ceiling.
        let size_in = |bodies: &[(String, String, bytes::Bytes)]| -> String {
            let (_, _, body) = bodies
                .iter()
                .find(|(m, p, _)| m == "POST" && path_of(p).ends_with("/jobs"))
                .expect("the Job create was attempted");
            let job: Value = serde_json::from_slice(body).unwrap();
            job["spec"]["template"]["spec"]["volumes"]
                .as_array()
                .unwrap()
                .iter()
                .find(|v| v["name"] == "scratch")
                .unwrap()["emptyDir"]["sizeLimit"]
                .as_str()
                .unwrap()
                .to_string()
        };
        // background
        let (client, seen) = route_client(|method, path, _| match (method, path_of(path)) {
            ("POST", p) if p.ends_with("/jobs") => (500, status_json(500)),
            _ => (404, status_json(404)),
        });
        let _ = runner(client).with_scratch_max_mib(64).start_background(&start_req()).await;
        assert_eq!(size_in(&seen.lock().unwrap()), "64Mi", "background: the 256 MiB default clamped to 64");
        // foreground
        let (client, seen) = route_client(|method, path, _| match (method, path_of(path)) {
            ("POST", p) if p.ends_with("/jobs") => (500, status_json(500)),
            ("POST", p) if p.ends_with("/secrets") => (201, "{}".to_string()),
            _ => (404, status_json(404)),
        });
        let mut t = tool();
        t.scratch_mib = Some(4096);
        let _ = runner(client)
            .with_scratch_max_mib(1024)
            .attempt(&t, &inv(), &PrincipalId(uuid::Uuid::nil()), &[], None, None)
            .await;
        assert_eq!(size_in(&seen.lock().unwrap()), "1024Mi", "foreground: 4096 clamped to the ceiling");
    }

    #[tokio::test]
    async fn both_runner_paths_clamp_shm_with_the_runner_ceiling() {
        let shm_in = |bodies: &[(String, String, bytes::Bytes)]| -> String {
            let (_, _, body) = bodies
                .iter()
                .find(|(m, p, _)| m == "POST" && path_of(p).ends_with("/jobs"))
                .expect("the Job create was attempted");
            let job: Value = serde_json::from_slice(body).unwrap();
            job["spec"]["template"]["spec"]["volumes"]
                .as_array()
                .unwrap()
                .iter()
                .find(|v| v["name"] == "shm")
                .expect("a shm volume")["emptyDir"]["sizeLimit"]
                .as_str()
                .unwrap()
                .to_string()
        };
        // background: 4096 MiB asked, ceiling 64
        let (client, seen) = route_client(|method, path, _| match (method, path_of(path)) {
            ("POST", p) if p.ends_with("/jobs") => (500, status_json(500)),
            _ => (404, status_json(404)),
        });
        let mut req = start_req();
        req.tool.shm_mib = Some(4096);
        let _ = runner(client).with_shm_max_mib(64).start_background(&req).await;
        assert_eq!(shm_in(&seen.lock().unwrap()), "64Mi", "background: clamped to the runner's ceiling");
        // foreground: 4096 MiB asked, ceiling 1024
        let (client, seen) = route_client(|method, path, _| match (method, path_of(path)) {
            ("POST", p) if p.ends_with("/jobs") => (500, status_json(500)),
            ("POST", p) if p.ends_with("/secrets") => (201, "{}".to_string()),
            _ => (404, status_json(404)),
        });
        let mut t = tool();
        t.shm_mib = Some(4096);
        let _ = runner(client)
            .with_shm_max_mib(1024)
            .attempt(&t, &inv(), &PrincipalId(uuid::Uuid::nil()), &[], None, None)
            .await;
        assert_eq!(shm_in(&seen.lock().unwrap()), "1024Mi", "foreground: clamped to the runner's ceiling");
        // no `with_shm_max_mib`: the default ceiling (1024) applies on the background path; 2000 MiB gives 1024Mi
        let (client, seen) = route_client(|method, path, _| match (method, path_of(path)) {
            ("POST", p) if p.ends_with("/jobs") => (500, status_json(500)),
            _ => (404, status_json(404)),
        });
        let mut req = start_req();
        req.tool.shm_mib = Some(2000);
        let _ = runner(client).start_background(&req).await;
        assert_eq!(shm_in(&seen.lock().unwrap()), "1024Mi", "the default ceiling is 1024");
    }

    fn proxy_runner(client: kube::Client, proxy: Option<&str>) -> K8sJobRunner {
        let cat = Catalog::from_json(&json!({ "entries": [
            { "id": "web", "public": { "hosts": ["api.example.org"] } },
            { "id": "db", "tcp": { "hosts": ["db.corp.example"], "ports": [5432] } },
            { "id": "echo", "host": "echo", "port": 8080, "scheme": "http", "position": "header", "base_url_envs": {} }
        ]})).unwrap();
        K8sJobRunner::new(client, "kubeclaw".into(), KeyRing::generate("k1"), cat, "10.96.0.53".into(), "kubeclaw-coordinator:test".into())
            .with_job_registry(crate::jobs::k8s::pod_record::fake::FakeRegistry::arc())
            .with_broker_proxy(proxy.map(str::to_string))
    }

    pub(in crate::jobs::k8s) fn egress_runner(client: kube::Client, profiles: &str) -> K8sJobRunner {
        proxy_runner(client, None).with_egress_profiles(std::sync::Arc::new(
            crate::egress::EgressProfiles::parse(profiles).unwrap(),
        ))
    }

    pub(in crate::jobs::k8s) fn profiles_for(name: &str, image: &str) -> String {
        json!({"profiles": [{
            "name": "scan", "tools": [{"name": name, "image": image}],
            "dns": "cluster", "ping": true, "capabilities": ["NET_RAW"]
        }]})
        .to_string()
    }

    #[tokio::test]
    async fn both_runner_paths_apply_the_bound_posture() {
        for bg in [false, true] {
            let (client, seen) = route_client(|method, path, _| match (method, path_of(path)) {
                ("POST", p) if p.ends_with("/jobs") => {
                    (201, json!({"metadata": {"name": "j", "uid": "u-1"}}).to_string())
                }
                ("POST", p) if p.ends_with("/secrets") => (201, "{}".to_string()),
                _ => (404, status_json(404)),
            });
            let t = tool();
            let r = egress_runner(client, &profiles_for(&t.name, &t.image));
            if bg {
                let mut req = start_req();
                req.tool = t.clone();
                let _ = r.start_background(&req).await;
            } else {
                let _ = r.attempt(&t, &inv(), &PrincipalId(uuid::Uuid::new_v4()), &[], None, None).await;
            }
            let seen = seen.lock().unwrap();
            let (_, _, body) =
                seen.iter().find(|(m, p, _)| m == "POST" && path_of(p).ends_with("/jobs")).expect("a Job");
            let job: Value = serde_json::from_slice(body).unwrap();
            let pod = &job["spec"]["template"]["spec"];
            let labels = &job["spec"]["template"]["metadata"]["labels"];
            assert_eq!(labels["kubeclaw.io/egress-profile"], "scan", "bg={bg}");
            assert_eq!(pod["dnsPolicy"], "ClusterFirst", "bg={bg}");
            assert!(pod.get("dnsConfig").is_none(), "bg={bg}");
            assert_eq!(pod["securityContext"]["sysctls"][0]["name"], "net.ipv4.ping_group_range", "bg={bg}");
            assert_eq!(pod["containers"][0]["securityContext"]["capabilities"]["add"], json!(["NET_RAW"]), "bg={bg}");
            assert_eq!(pod["containers"][0]["securityContext"]["allowPrivilegeEscalation"], true, "bg={bg}");
        }
    }

    /// A reload (an install into the runner's handle) changes the NEXT Job: a removed binding runs unprofiled, and a snapshot taken
    /// before the install is unchanged.
    #[tokio::test]
    async fn an_install_changes_the_next_job_and_leaves_an_earlier_snapshot_alone() {
        let t = tool();
        let (client, seen) = created_api();
        let r = egress_runner(client, &profiles_for(&t.name, &t.image));
        let before = r.egress_snapshot();
        let _ = r.attempt(&t, &inv(), &PrincipalId(uuid::Uuid::new_v4()), &[], None, None).await;
        let job = posted_job(&seen).expect("a Job");
        assert_eq!(job["spec"]["template"]["metadata"]["labels"]["kubeclaw.io/egress-profile"], "scan");
        r.egress.install(std::sync::Arc::new(crate::egress::EgressProfiles::default()));
        assert!(before.binding_for(&t.name).is_some(), "a snapshot taken before the install is unchanged");
        seen.lock().unwrap().clear();
        let _ = r.attempt(&t, &inv(), &PrincipalId(uuid::Uuid::new_v4()), &[], None, None).await;
        let job = posted_job(&seen).expect("a Job");
        assert!(job["spec"]["template"]["metadata"]["labels"].get("kubeclaw.io/egress-profile").is_none(), "{job}");
        assert!(job["spec"]["template"]["spec"].get("dnsPolicy").is_none_or(|d| d != "ClusterFirst"), "{job}");
    }

    /// Admission/spawn consistency: a call admitted under one gate and spawned under another (a reload in between) is refused by both runner paths before any
    /// Secret or Job; the same gate, or no admitted gate, creates the Job.
    #[tokio::test]
    async fn a_spawn_refuses_a_call_admitted_under_another_profile_version() {
        let t = tool();
        let profiles = profiles_for(&t.name, &t.image);
        let now = crate::egress::EgressProfiles::parse(&profiles).unwrap().gate(&t.name, &t.image);
        let crate::egress::EgressGate::Bound { profile, posture, .. } = now.clone() else { panic!("{now:?}") };
        let stale = [
            crate::egress::EgressGate::Bound { profile: profile.clone(), requires_approval: true, posture: posture.clone() },
            crate::egress::EgressGate::Bound { profile: profile.clone(), requires_approval: false, posture: "0".repeat(16) },
            crate::egress::EgressGate::Unbound,
        ];
        for admitted in stale {
            for bg in [false, true] {
                let (client, seen) = created_api();
                let r = egress_runner(client, &profiles);
                let mut i = inv();
                i.egress_admitted = Some(admitted.clone());
                if bg {
                    let mut req = start_req();
                    req.tool = t.clone();
                    req.inv = i;
                    assert!(matches!(r.start_background(&req).await.unwrap(), StartOutcome::Failed(_)), "{admitted:?}");
                } else {
                    match r.attempt(&t, &i, &PrincipalId(uuid::Uuid::new_v4()), &[], None, None).await.unwrap() {
                        JobResult::Error { stderr_tail, .. } => assert!(
                            stderr_tail.contains("egress profile for 'scan_site' changed while this call was being started"),
                            "{stderr_tail}"
                        ),
                        other => panic!("expected a refusal, got {other:?}"),
                    }
                }
                assert!(posted_job(&seen).is_none() && !touched_secrets(&seen), "bg={bg} {admitted:?}: nothing created");
            }
        }
        for admitted in [Some(now.clone()), None] {
            for bg in [false, true] {
                let (client, seen) = created_api();
                let r = egress_runner(client, &profiles);
                let mut i = inv();
                i.egress_admitted = admitted.clone();
                if bg {
                    let mut req = start_req();
                    req.tool = t.clone();
                    req.inv = i;
                    let _ = r.start_background(&req).await;
                } else {
                    let _ = r.attempt(&t, &i, &PrincipalId(uuid::Uuid::new_v4()), &[], None, None).await;
                }
                assert!(posted_job(&seen).is_some(), "bg={bg} {admitted:?}: the Job is created");
            }
        }
    }

    /// A captured-log writer for the P11 spawn line (same `MakeWriter` pattern as `tests/catalog_drift.rs`).
    #[derive(Clone, Default)]
    pub(in crate::jobs::k8s) struct LogBuf(pub(in crate::jobs::k8s) std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for LogBuf {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogBuf {
        type Writer = LogBuf;
        fn make_writer(&'a self) -> LogBuf {
            self.clone()
        }
    }

    /// The process-wide capture buffer. A scoped `set_default` is unreliable in this many-threaded lib test binary (the
    /// callsite interest cache races other threads and the INFO line is intermittently dropped), so one global
    /// subscriber is installed once; each assertion filters by its own unique tool name.
    pub(in crate::jobs::k8s) fn global_log() -> LogBuf {
        static LOG: std::sync::OnceLock<LogBuf> = std::sync::OnceLock::new();
        LOG.get_or_init(|| {
            let buf = LogBuf::default();
            let sub = tracing_subscriber::fmt().with_writer(buf.clone()).with_ansi(false).finish();
            let _ = tracing::subscriber::set_global_default(sub);
            buf
        })
        .clone()
    }

    /// A profiled Job logs `egress_profile=<p> tool=<t> image=<i> job=<j>` on both runner paths; an unprofiled
    /// Job logs no such line (the profiled runs are the control: the capture works, so absence is meaningful).
    #[tokio::test]
    async fn a_profiled_spawn_logs_the_profile_tool_image_and_job_and_an_unprofiled_one_does_not() {
        let log = global_log();
        for bg in [false, true] {
            for profiled in [true, false] {
                let (client, _seen) = route_client(|method, path, _| match (method, path_of(path)) {
                    ("POST", p) if p.ends_with("/jobs") => {
                        (201, json!({"metadata": {"name": "j", "uid": "u-1"}}).to_string())
                    }
                    ("POST", p) if p.ends_with("/secrets") => (201, "{}".to_string()),
                    _ => (404, status_json(404)),
                });
                let mut t = tool();
                t.name = format!("logprobe_{}_{}", if bg { "bg" } else { "fg" }, if profiled { "p" } else { "u" });
                let r = if profiled {
                    egress_runner(client, &profiles_for(&t.name, &t.image))
                } else {
                    proxy_runner(client, None)
                };
                if bg {
                    let mut req = start_req();
                    req.tool = t.clone();
                    let _ = r.start_background(&req).await;
                } else {
                    let _ = r.attempt(&t, &inv(), &PrincipalId(uuid::Uuid::new_v4()), &[], None, None).await;
                }
                let text = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
                let mine: Vec<&str> = text.lines().filter(|l| l.contains(&t.name)).collect();
                let want = format!("egress_profile=scan tool={} image={} job=", t.name, t.image);
                assert_eq!(mine.iter().any(|l| l.contains(&want)), profiled, "bg={bg} profiled={profiled}: {mine:?}");
                assert!(profiled || !mine.iter().any(|l| l.contains("egress_profile=")), "bg={bg}: {mine:?}");
            }
        }
    }

    /// The runner re-resolves the binding itself (a second lock behind the tool-call gate), so a
    /// mismatched image creates neither a Secret nor a Job on either path.
    #[tokio::test]
    async fn both_runner_paths_refuse_a_mismatched_image_before_creating_anything() {
        for bg in [false, true] {
            let (client, seen) = route_client(|_, _, _| (201, "{}".to_string()));
            let t = tool();
            let r = egress_runner(client, &profiles_for(&t.name, "example.com/scan@sha256:other"));
            if bg {
                let mut req = start_req();
                req.tool = t.clone();
                match r.start_background(&req).await.expect("a failed start is not an Err") {
                    StartOutcome::Failed(_) => {}
                    other => panic!("bg: expected Failed, got {other:?}"),
                }
            } else {
                let out = r.attempt(&t, &inv(), &PrincipalId(uuid::Uuid::new_v4()), &[], None, None).await.unwrap();
                assert!(matches!(out, JobResult::Error { .. }), "fg: {out:?}");
            }
            let creates = seen.lock().unwrap().iter().filter(|(m, _, _)| m == "POST").count();
            assert_eq!(creates, 0, "bg={bg}: nothing may be created for a mismatched image");
        }
    }

    /// Runs one call and returns (Job body, Secret body) as JSON. The mock accepts the Secret (201) and the Job
    /// (201 with a uid, which the background path needs for the ownerReference) and 404s everything else.
    async fn captured(bg: bool, creds: &[&str], proxy: Option<&str>) -> (Value, Value) {
        let (client, seen) = route_client(|method, path, _| match (method, path_of(path)) {
            ("POST", p) if p.ends_with("/jobs") => (201, json!({"metadata": {"name": "j", "uid": "u-1"}}).to_string()),
            ("POST", p) if p.ends_with("/secrets") => (201, "{}".to_string()),
            _ => (404, status_json(404)),
        });
        let mut t = tool();
        t.credentials = creds.iter().map(|c| c.to_string()).collect();
        let r = proxy_runner(client, proxy);
        if bg {
            let mut req = start_req();
            req.tool = t;
            let _ = r.start_background(&req).await;
        } else {
            let _ = r.attempt(&t, &inv(), &PrincipalId(uuid::Uuid::new_v4()), &[], None, None).await;
        }
        let seen = seen.lock().unwrap();
        let body_of = |suffix: &str| -> Value {
            let (_, _, b) = seen.iter().find(|(m, p, _)| m == "POST" && path_of(p).ends_with(suffix)).unwrap_or_else(|| panic!("no POST {suffix}"));
            serde_json::from_slice(b).unwrap()
        };
        (body_of("/jobs"), body_of("/secrets"))
    }

    fn env_names(job: &Value) -> Vec<String> {
        job["spec"]["template"]["spec"]["containers"][0]["env"].as_array().unwrap().iter().map(|e| e["name"].as_str().unwrap().to_string()).collect()
    }

    #[tokio::test]
    async fn both_runner_paths_inject_the_proxy_only_with_the_variable_and_a_connect_credential() {
        for bg in [false, true] {
            let (job, secret) = captured(bg, &["web"], Some("broker.ns.svc:8443")).await;
            let n = env_names(&job);
            let at = n.iter().position(|x| x == "KUBECLAW_PROXY_TOKEN").unwrap_or_else(|| panic!("bg={bg}: {n:?}"));
            assert_eq!(n[at..], ["KUBECLAW_PROXY_TOKEN", "HTTPS_PROXY", "https_proxy", "KUBECLAW_PROXY_HOSTPORT", "HOME", "TMPDIR"], "bg={bg}");
            let token_env = &job["spec"]["template"]["spec"]["containers"][0]["env"][at];
            assert_eq!(token_env["valueFrom"]["secretKeyRef"]["key"], "token");
            assert_eq!(token_env["valueFrom"]["secretKeyRef"]["name"], secret["metadata"]["name"], "bg={bg}: the Job references the Secret it created");
            // Positive control: the Secret carries the minted JWT; the Job body never does.
            let jwt = secret["stringData"]["token"].as_str().unwrap();
            assert!(jwt.starts_with("eyJ"), "bg={bg}: {jwt}");
            assert!(!job.to_string().contains(jwt), "bg={bg}: the token text is in the Job body");
            // A tcp credential alone gets all four variables too, HOSTPORT being the bare authority.
            let (job, _) = captured(bg, &["db"], Some("broker.ns.svc:8443")).await;
            let n = env_names(&job);
            let at = n.iter().position(|x| x == "KUBECLAW_PROXY_TOKEN").unwrap_or_else(|| panic!("bg={bg} tcp: {n:?}"));
            assert_eq!(
                n[at..],
                ["KUBECLAW_PROXY_TOKEN", "HTTPS_PROXY", "https_proxy", "KUBECLAW_PROXY_HOSTPORT", "HOME", "TMPDIR"],
                "bg={bg} tcp"
            );
            let hp = &job["spec"]["template"]["spec"]["containers"][0]["env"][at + 3];
            assert_eq!(*hp, json!({"name": "KUBECLAW_PROXY_HOSTPORT", "value": "broker.ns.svc:8443"}), "bg={bg}");
            // A non-public credential, and a runner without the variable, get no proxy env.
            let (job, _) = captured(bg, &["echo"], Some("broker.ns.svc:8443")).await;
            assert!(!env_names(&job).iter().any(|x| x == "HTTPS_PROXY" || x == "KUBECLAW_PROXY_TOKEN" || x == "KUBECLAW_PROXY_HOSTPORT"), "bg={bg}: non-public credential");
            let (job, _) = captured(bg, &["web"], None).await;
            assert!(!env_names(&job).iter().any(|x| x == "HTTPS_PROXY" || x == "KUBECLAW_PROXY_TOKEN" || x == "KUBECLAW_PROXY_HOSTPORT"), "bg={bg}: no variable");
        }
    }

    #[test]
    fn the_job_has_deterministic_names_labels_and_the_foreground_pod_template() {
        let j = spec(Some(&bgspec(60)));
        assert_eq!(j["metadata"]["name"], format!("kubeclaw-bg-{TASK}"));
        assert_eq!(bg_job_name(tid()).len(), 48);
        assert_eq!(bg_secret_name(tid()), format!("kubeclaw-bg-token-{TASK}"));
        assert_eq!(bg_secret_name(tid()).len(), 54);
        let mut want = j["spec"]["template"]["metadata"]["labels"].clone();
        want["kubeclaw.io/source"] = json!("background");
        want["kubeclaw.io/task-id"] = json!(TASK);
        assert_eq!(j["metadata"]["labels"], want, "the Job's labels are the pod template's plus source and task id");
        assert_eq!(j["metadata"]["labels"]["kubeclaw.io/tool"], "scan_site");
        assert!(
            j["metadata"].get("annotations").is_none(),
            "kubeclaw.io/fed is absent until fed"
        );
        // The T3 posture: the pod template is BYTE-FOR-BYTE the foreground one (`workload=true` is load-bearing), except for the egress
        // job-id annotation, which a background Job carries as its task id.
        let mut template = j["spec"]["template"].clone();
        assert_eq!(template["metadata"]["annotations"], json!({"kubeclaw.io/job-id": TASK}));
        template["metadata"].as_object_mut().unwrap().remove("annotations");
        // The foreground Job carries the id of its registration the same way.
        let mut foreground = spec(None)["spec"]["template"].clone();
        assert_eq!(foreground["metadata"]["annotations"], json!({"kubeclaw.io/job-id": uuid::Uuid::from_u128(0x5a5a).to_string()}));
        foreground["metadata"].as_object_mut().unwrap().remove("annotations");
        assert_eq!(template, foreground);
        assert_eq!(
            j["spec"]["template"]["metadata"]["labels"]["kubeclaw.io/workload"],
            "true"
        );
        assert_eq!(
            j["spec"]["template"]["spec"]["volumes"][0]["secret"]["secretName"],
            bg_secret_name(tid())
        );
    }

    #[test]
    fn the_token_secret_is_owned_by_the_job_without_block_owner_deletion() {
        let created: K8sJob = serde_json::from_value(
            json!({"metadata": {"name": bg_job_name(tid()), "uid": "uid-123"}}),
        )
        .unwrap();
        let s = job_owned_secret_json(
            "ns",
            &bg_secret_name(tid()),
            &created,
            json!({"token": "t"}),
        )
        .unwrap();
        assert_eq!(s["metadata"]["name"], bg_secret_name(tid()));
        assert_eq!(
            s["metadata"]["ownerReferences"],
            json!([{"apiVersion": "batch/v1", "kind": "Job", "name": bg_job_name(tid()), "uid": "uid-123", "controller": false}])
        );
        assert!(
            s["metadata"]["ownerReferences"][0]
                .get("blockOwnerDeletion")
                .is_none(),
            "SD7"
        );
        assert_eq!(s["stringData"], json!({"token": "t"}));
    }

    // ----- classify_background: one fixture per shape of spec §9.2 -----

    fn job(annotations: Value, conditions: Value, deleting: bool) -> K8sJob {
        let mut v = json!({"metadata": {"name": bg_job_name(tid())}, "spec": {"template": {"spec": {"containers": []}}}, "status": {"conditions": conditions}});
        if !annotations.is_null() {
            v["metadata"]["annotations"] = annotations;
        }
        if deleting {
            v["metadata"]["deletionTimestamp"] = json!("2026-10-07T00:00:00Z");
        }
        serde_json::from_value(v).unwrap()
    }
    fn fed_ann() -> Value {
        json!({"kubeclaw.io/fed": "true"})
    }
    fn cs(state: Value) -> Value {
        json!([{"name": "tool", "ready": false, "restartCount": 0, "image": "i", "imageID": "", "state": state}])
    }
    fn pod(phase: &str, statuses: Value) -> Pod {
        let mut v = json!({"metadata": {"name": "p1"}, "status": {"phase": phase}});
        if !statuses.is_null() {
            v["status"]["containerStatuses"] = statuses;
        }
        serde_json::from_value(v).unwrap()
    }
    /// A pod carrying the kubelet's eviction verdict at pod level.
    fn evicted_pod(statuses: Value) -> Pod {
        let mut v = json!({"metadata": {"name": "p1"}, "status": {"phase": "Failed", "reason": "Evicted",
            "message": "Pod ephemeral local storage usage exceeds the total limit of containers 8Mi."}});
        if !statuses.is_null() {
            v["status"]["containerStatuses"] = statuses;
        }
        serde_json::from_value(v).unwrap()
    }
    pub(in crate::jobs::k8s) fn running() -> Value {
        cs(json!({"running": {"startedAt": "2026-10-07T00:00:00Z"}}))
    }
    fn terminated(code: i32, reason: &str, started: bool) -> Value {
        let mut t = json!({"exitCode": code, "reason": reason});
        if started {
            t["startedAt"] = json!("2026-10-07T00:00:00Z");
            t["finishedAt"] = json!("2026-10-07T00:00:01Z");
        }
        cs(json!({"terminated": t}))
    }
    fn waiting(reason: &str) -> Value {
        cs(json!({"waiting": {"reason": reason}}))
    }
    fn complete() -> Value {
        json!([{"type": "Complete", "status": "True"}])
    }
    fn failed(reason: &str) -> Value {
        json!([{"type": "Failed", "status": "True", "reason": reason}])
    }
    fn none() -> Value {
        json!([])
    }

    #[test]
    fn classify_background_maps_every_row_of_the_decision_table() {
        use BgObservation::*;
        let f = |fed: bool| if fed { fed_ann() } else { Value::Null };
        // 1: a definitive 404.
        assert_eq!(classify_background(None, &[]), Missing);
        // 2: deletionTimestamp with no terminal condition.
        assert_eq!(
            classify_background(
                Some(&job(f(true), none(), true)),
                &[pod("Running", running())]
            ),
            Terminating
        );
        // 3: DeadlineExceeded wins over a terminated container with exit 137 (and over a pod that is gone).
        assert_eq!(
            classify_background(
                Some(&job(f(true), failed("DeadlineExceeded"), false)),
                &[pod("Failed", terminated(137, "Error", true))]
            ),
            DeadlineExceeded
        );
        assert_eq!(
            classify_background(Some(&job(f(true), failed("DeadlineExceeded"), false)), &[]),
            DeadlineExceeded
        );
        // 4: Complete / Failed(other), main terminated, fed.
        assert_eq!(
            classify_background(
                Some(&job(f(true), complete(), false)),
                &[pod("Succeeded", terminated(0, "Completed", true))]
            ),
            Finished {
                exit_code: 0,
                reason: Some("Completed".into()),
                fed: true
            }
        );
        assert_eq!(
            classify_background(
                Some(&job(f(true), failed("BackoffLimitExceeded"), false)),
                &[pod("Failed", terminated(1, "Error", true))]
            ),
            Finished {
                exit_code: 1,
                reason: Some("Error".into()),
                fed: true
            }
        );
        // 5: terminal and the pod is absent.
        assert_eq!(
            classify_background(Some(&job(f(true), complete(), false)), &[]),
            PodLost
        );
        // 6 / 7: active, main terminated: fed -> Finished{fed:true}; NOT fed -> Finished{fed:false} (decide fails it).
        assert_eq!(
            classify_background(
                Some(&job(f(true), none(), false)),
                &[pod("Running", terminated(0, "Completed", true))]
            ),
            Finished {
                exit_code: 0,
                reason: Some("Completed".into()),
                fed: true
            }
        );
        assert_eq!(
            classify_background(
                Some(&job(f(false), none(), false)),
                &[pod("Running", terminated(0, "Completed", true))]
            ),
            Finished {
                exit_code: 0,
                reason: Some("Completed".into()),
                fed: false
            }
        );
        // 8: pod phase Failed with only the SYNTHETIC terminated state (started_at null): evicted / node shutdown.
        assert_eq!(
            classify_background(
                Some(&job(f(true), none(), false)),
                &[pod(
                    "Failed",
                    terminated(137, "ContainerStatusUnknown", false)
                )]
            ),
            PodLost
        );
        assert_eq!(
            classify_background(
                Some(&job(f(true), none(), false)),
                &[pod("Failed", Value::Null)]
            ),
            PodLost
        );
        // OOMKilled with a real termination record is a RESULT (exit 137), not a lost pod.
        assert_eq!(
            classify_background(
                Some(&job(f(true), none(), false)),
                &[pod("Failed", terminated(137, "OOMKilled", true))]
            ),
            Finished {
                exit_code: 137,
                reason: Some("OOMKilled".into()),
                fed: true
            }
        );
        // 9 / 10: active, pod absent: fed -> PodLost; not fed -> Pending{fed:false}.
        assert_eq!(
            classify_background(Some(&job(f(true), none(), false)), &[]),
            PodLost
        );
        assert_eq!(
            classify_background(Some(&job(f(false), none(), false)), &[]),
            Pending { fed: false }
        );
        // 11 / 12: Pending, ContainerCreating, ImagePullBackOff, Unschedulable: not fed -> Pending{false}; fed -> Pending{true}.
        for w in [
            "ContainerCreating",
            "ImagePullBackOff",
            "ErrImagePull",
            "PodInitializing",
        ] {
            assert_eq!(
                classify_background(
                    Some(&job(f(false), none(), false)),
                    &[pod("Pending", waiting(w))]
                ),
                Pending { fed: false },
                "{w}"
            );
            assert_eq!(
                classify_background(
                    Some(&job(f(true), none(), false)),
                    &[pod("Pending", waiting(w))]
                ),
                Pending { fed: true },
                "{w} fed"
            );
        }
        assert_eq!(
            classify_background(
                Some(&job(f(false), none(), false)),
                &[pod("Pending", Value::Null)]
            ),
            Pending { fed: false },
            "unschedulable: no container statuses yet"
        );
        // 13 / 14: main running.
        assert_eq!(
            classify_background(
                Some(&job(f(true), none(), false)),
                &[pod("Running", running())]
            ),
            Running { fed: true }
        );
        assert_eq!(
            classify_background(
                Some(&job(f(false), none(), false)),
                &[pod("Running", running())]
            ),
            Running { fed: false }
        );
        // 15: phase Unknown (node unreachable): never a lost pod by itself.
        assert_eq!(
            classify_background(
                Some(&job(f(true), none(), false)),
                &[pod("Unknown", running())]
            ),
            Running { fed: true }
        );
        assert_eq!(
            classify_background(
                Some(&job(f(true), none(), false)),
                &[pod("Unknown", Value::Null)]
            ),
            Running { fed: true }
        );
        assert_eq!(
            classify_background(
                Some(&job(f(false), none(), false)),
                &[pod("Unknown", Value::Null)]
            ),
            Pending { fed: false }
        );
        // The annotation must be exactly "true" (a malformed value is NOT fed).
        let odd = job(json!({"kubeclaw.io/fed": "True"}), none(), false);
        assert_eq!(
            classify_background(Some(&odd), &[pod("Running", running())]),
            Running { fed: false }
        );
    }

    #[test]
    fn classify_background_maps_an_evicted_pod_to_pod_lost_and_deadline_exceeded_still_wins() {
        use BgObservation::*;
        let fed = || job(fed_ann(), none(), false);
        // Evicted with a REAL terminated state (exit 137, started): a lost pod, not a "tool exited 137" result.
        assert_eq!(
            classify_background(Some(&fed()), &[evicted_pod(terminated(137, "Error", true))]),
            PodLost
        );
        // Evicted, synthetic state only, and with no container status at all.
        assert_eq!(
            classify_background(Some(&fed()), &[evicted_pod(terminated(137, "ContainerStatusUnknown", false))]),
            PodLost
        );
        assert_eq!(classify_background(Some(&fed()), &[evicted_pod(Value::Null)]), PodLost);
        // Evicted with a clean exit 0 (the tool trapped SIGTERM): still lost.
        assert_eq!(
            classify_background(Some(&fed()), &[evicted_pod(terminated(0, "Completed", true))]),
            PodLost
        );
        // Not fed yet: still PodLost (the pod is gone either way; `decide` fails it).
        assert_eq!(
            classify_background(Some(&job(Value::Null, none(), false)), &[evicted_pod(Value::Null)]),
            PodLost
        );
        // DeadlineExceeded keeps precedence over the eviction; so does Terminating.
        assert_eq!(
            classify_background(
                Some(&job(fed_ann(), failed("DeadlineExceeded"), false)),
                &[evicted_pod(terminated(137, "Error", true))]
            ),
            DeadlineExceeded
        );
        assert_eq!(
            classify_background(Some(&job(fed_ann(), none(), true)), &[evicted_pod(Value::Null)]),
            Terminating
        );
        // Controls: a Failed pod that is NOT evicted with a real terminated state is still a result,
        // and a Failed+Evicted reason on a Running phase is not an eviction.
        assert_eq!(
            classify_background(Some(&fed()), &[pod("Failed", terminated(137, "OOMKilled", true))]),
            Finished { exit_code: 137, reason: Some("OOMKilled".into()), fed: true }
        );
        let mut running_with_reason = json!({"metadata": {"name": "p1"}, "status": {"phase": "Running", "reason": "Evicted"}});
        running_with_reason["status"]["containerStatuses"] = running();
        let running_with_reason: Pod = serde_json::from_value(running_with_reason).unwrap();
        assert_eq!(classify_background(Some(&fed()), &[running_with_reason]), Running { fed: true });
    }

    // ----- log_read_to_result: the 8 MiB boundary, UTF-8 and the 404 / 5xx split -----

    fn api_err(code: u16) -> kube::Error {
        kube::Error::Api(kube::core::ErrorResponse {
            status: "Failure".into(),
            message: "m".into(),
            reason: "r".into(),
            code,
        })
    }

    #[test]
    fn the_log_boundary_is_exact_and_a_cut_multibyte_character_is_too_large_not_invalid_utf8() {
        let json_of = |n: usize| {
            let pad = n - r#"{"p":""}"#.len();
            format!(r#"{{"p":"{}"}}"#, "a".repeat(pad))
        };
        let exact = json_of(BACKGROUND_LOG_LIMIT_BYTES);
        assert_eq!(exact.len(), BACKGROUND_LOG_LIMIT_BYTES);
        assert!(
            matches!(
                log_read_to_result(0, Some("Completed"), Ok(exact), BACKGROUND_LOG_LIMIT_BYTES).unwrap(),
                JobResult::Ok(_)
            ),
            "exactly 8 MiB parses"
        );
        let over = json_of(BACKGROUND_LOG_LIMIT_BYTES + 1);
        assert_eq!(
            log_read_to_result(0, Some("Completed"), Ok(over), BACKGROUND_LOG_LIMIT_BYTES).unwrap(),
            JobResult::Error {
                exit_code: 0,
                stderr_tail: "tool output too large".into()
            },
            "8 MiB + 1 byte"
        );
        // `limit_bytes` cut inside a multi-byte character: the read FAILS with FromUtf8 and carries the raw bytes.
        let mut cut = vec![b'x'; BACKGROUND_LOG_LIMIT_BYTES];
        cut.push(0xC3); // first byte of a two-byte character; the limit (LIMIT + 1) ends here
        let e = kube::Error::FromUtf8(String::from_utf8(cut).unwrap_err());
        assert_eq!(
            log_read_to_result(0, None, Err(e), BACKGROUND_LOG_LIMIT_BYTES).unwrap(),
            JobResult::Error { exit_code: 0, stderr_tail: "tool output too large".into() },
            "a truncated oversized log is too large, never an 'invalid UTF-8' success-looking error"
        );
        // A genuinely invalid short log is a definitive error carrying the container's own exit code.
        let bad = kube::Error::FromUtf8(String::from_utf8(vec![b'o', b'k', 0xFF]).unwrap_err());
        assert_eq!(
            log_read_to_result(0, None, Err(bad), BACKGROUND_LOG_LIMIT_BYTES).unwrap(),
            JobResult::Error {
                exit_code: 0,
                stderr_tail: "tool output was not valid UTF-8".into()
            }
        );
        // A non-zero exit keeps its real code in the too-large arms (spec 4.6): `tool exited 3: tool output too large`.
        let over = "x".repeat(BACKGROUND_LOG_LIMIT_BYTES + 1);
        assert_eq!(
            log_read_to_result(3, None, Ok(over), BACKGROUND_LOG_LIMIT_BYTES).unwrap(),
            JobResult::Error { exit_code: 3, stderr_tail: "tool output too large".into() }
        );
        let mut cut = vec![b'x'; BACKGROUND_LOG_LIMIT_BYTES];
        cut.push(0xC3);
        let e = kube::Error::FromUtf8(String::from_utf8(cut).unwrap_err());
        assert_eq!(
            log_read_to_result(137, Some("OOMKilled"), Err(e), BACKGROUND_LOG_LIMIT_BYTES).unwrap(),
            JobResult::Error { exit_code: 137, stderr_tail: "tool output too large".into() }
        );
        // the 404 arm is NOT a process result: it keeps the fixed placeholder 1
        assert!(matches!(
            log_read_to_result(0, None, Err(api_err(404)), BACKGROUND_LOG_LIMIT_BYTES).unwrap(),
            JobResult::Error { exit_code: 1, .. }
        ));
    }

    #[test]
    fn the_log_result_distinguishes_a_definitive_404_from_a_retryable_error_and_keeps_the_foreground_mapping(
    ) {
        let gone = log_read_to_result(0, None, Err(api_err(404)), BACKGROUND_LOG_LIMIT_BYTES).unwrap();
        assert_eq!(
            gone,
            JobResult::Error {
                exit_code: 1,
                stderr_tail: "the tool could not be run".into()
            }
        );
        for code in [500u16, 503, 429, 403] {
            assert!(
                log_read_to_result(0, None, Err(api_err(code)), BACKGROUND_LOG_LIMIT_BYTES).is_err(),
                "{code} is retried, not a result"
            );
        }
        assert_eq!(
            log_read_to_result(0, None, Ok(r#"{"a": 1}"#.into()), BACKGROUND_LOG_LIMIT_BYTES).unwrap(),
            JobResult::Ok(json!({"a": 1}))
        );
        assert!(matches!(
            log_read_to_result(0, None, Ok("not json".into()), BACKGROUND_LOG_LIMIT_BYTES).unwrap(),
            JobResult::Error { exit_code: 0, .. }
        ));
        assert!(
            matches!(
                log_read_to_result(0, None, Ok("{\"a\":1}\nWARN x".into()), BACKGROUND_LOG_LIMIT_BYTES).unwrap(),
                JobResult::Error { exit_code: 0, .. }
            ),
            "trailing garbage after the JSON"
        );
        assert!(
            matches!(
                log_read_to_result(0, None, Ok("{\"a\":1}\u{0}".into()), BACKGROUND_LOG_LIMIT_BYTES).unwrap(),
                JobResult::Error { exit_code: 0, .. }
            ),
            "a stray NUL"
        );
        match log_read_to_result(137, Some("OOMKilled"), Ok("partial".into()), BACKGROUND_LOG_LIMIT_BYTES).unwrap() {
            JobResult::Error {
                exit_code: 137,
                stderr_tail,
            } => assert!(stderr_tail.contains("OOMKilled")),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_coordinator_role_may_patch_jobs() {
        let rbac = include_str!("../../../../../deploy/base/coordinator-rbac.yaml");
        let after = rbac
            .split("resources: [\"jobs\"]")
            .nth(1)
            .expect("the jobs rule");
        let verbs = after
            .lines()
            .find(|l| l.contains("verbs:"))
            .expect("its verbs");
        let list = verbs
            .split_once('[')
            .and_then(|(_, r)| r.split_once(']'))
            .map(|(l, _)| l)
            .expect("a verbs list");
        let mut got: Vec<&str> = list
            .split(',')
            .map(|v| v.trim().trim_matches('"'))
            .collect();
        got.sort_unstable();
        assert_eq!(
            got,
            ["create", "delete", "get", "list", "patch", "watch"],
            "exactly these verbs, nothing broader: {verbs}"
        );
    }
    // ----- a route-addressed mock apiserver (the sequential mock_client cannot express uids, lists or ordering) -----

    use bytes::Bytes;
    use http_body_util::{BodyExt, Full};
    use std::sync::Arc;

    pub(in crate::jobs::k8s) type Seen = Arc<std::sync::Mutex<Vec<(String, String, Bytes)>>>;

    pub(in crate::jobs::k8s) fn route_client(
        handler: impl Fn(&str, &str, &Bytes) -> (u16, String) + Send + Sync + 'static,
    ) -> (kube::Client, Seen) {
        let seen: Seen = Arc::default();
        let handler = Arc::new(handler);
        let seen_for_svc = seen.clone();
        let svc = tower::service_fn(move |req: http::Request<kube::client::Body>| {
            let (handler, seen) = (handler.clone(), seen_for_svc.clone());
            async move {
                let method = req.method().to_string();
                let path = req
                    .uri()
                    .path_and_query()
                    .map(|p| p.to_string())
                    .unwrap_or_default();
                let body = req
                    .into_body()
                    .collect()
                    .await
                    .expect("request body")
                    .to_bytes();
                seen.lock()
                    .unwrap()
                    .push((method.clone(), path.clone(), body.clone()));
                let (status, text) = handler(&method, &path, &body);
                Ok::<_, std::convert::Infallible>(
                    http::Response::builder()
                        .status(status)
                        .header("content-type", "application/json")
                        .body(Full::new(Bytes::from(text)))
                        .unwrap(),
                )
            }
        });
        (kube::Client::new(svc, "kubeclaw".to_string()), seen)
    }

    pub(in crate::jobs::k8s) fn runner(client: kube::Client) -> K8sJobRunner {
        runner_with(client, KeyRing::generate("k1"))
    }

    fn runner_with(client: kube::Client, ring: KeyRing) -> K8sJobRunner {
        K8sJobRunner::new(
            client,
            "kubeclaw".into(),
            ring,
            Catalog::default(),
            "10.96.0.53".into(),
            "kubeclaw-coordinator:test".into(),
        )
        .with_job_registry(crate::jobs::k8s::pod_record::fake::FakeRegistry::arc())
    }

    pub(in crate::jobs::k8s) fn status_json(code: u16) -> String {
        json!({"kind": "Status", "apiVersion": "v1", "metadata": {}, "status": "Failure", "message": "x", "reason": "r", "code": code}).to_string()
    }

    /// The controller reference the mock apiserver's Jobs (uid `job-uid-1`) put on their pods.
    pub(in crate::jobs::k8s) fn pod_owner() -> Value {
        json!({"apiVersion": "batch/v1", "kind": "Job", "name": "j", "uid": "job-uid-1", "controller": true})
    }

    pub(in crate::jobs::k8s) fn pod_list(pods: Vec<Value>) -> String {
        json!({"apiVersion": "v1", "kind": "PodList", "metadata": {}, "items": pods}).to_string()
    }

    pub(in crate::jobs::k8s) fn pod_json(phase: &str, statuses: Value) -> Value {
        let mut v = json!({"metadata": {"name": "p1", "uid": "pod-uid-1", "ownerReferences": [pod_owner()]}, "status": {"phase": phase, "podIP": "10.1.2.3"}});
        if !statuses.is_null() {
            v["status"]["containerStatuses"] = statuses;
        }
        v
    }

    pub(in crate::jobs::k8s) fn start_req() -> BackgroundStart {
        BackgroundStart {
            services: Default::default(),
            task: tid(),
            tool: tool(),
            inv: inv(),
            principal: PrincipalId(uuid::Uuid::new_v4()),
            attachments: vec![],
            delegation: Some("deleg".into()),
            identity: None,
            deadline_seconds: 14_400,
            created_at: chrono::Utc::now(),
        }
    }

    pub(in crate::jobs::k8s) fn path_of(p: &str) -> &str {
        p.split('?').next().unwrap()
    }

    #[tokio::test]
    async fn start_creates_the_job_then_the_secret_owned_by_it_and_marks_fed_only_after_the_stdin_write(
    ) {
        let (client, seen) = route_client(|method, path, body| match (method, path_of(path)) {
            ("POST", p) if p.ends_with("/jobs") => {
                let mut j: Value = serde_json::from_slice(body).unwrap();
                j["metadata"]["uid"] = json!("job-uid-1");
                (201, j.to_string())
            }
            ("POST", p) if p.ends_with("/secrets") => {
                (201, String::from_utf8_lossy(body).to_string())
            }
            ("GET", p) if p.ends_with("/pods") => {
                (200, pod_list(vec![pod_json("Running", running())]))
            }
            ("GET", p) if p.contains("/attach") => (500, status_json(500)), // the stdin write FAILS
            _ => (404, status_json(404)),
        });
        let ring = KeyRing::generate("k1");
        let out = runner_with(client, ring.clone())
            .start_background(&start_req())
            .await
            .unwrap();
        assert_eq!(
            out,
            crate::jobs::StartOutcome::Failed(JobResult::Error {
                exit_code: 1,
                stderr_tail: "the tool could not be run".into()
            }),
            "a failed attach is a failed START (never an Err that ends the turn)"
        );
        let s = seen.lock().unwrap().clone();
        let seq: Vec<(String, String)> = s
            .iter()
            .map(|(m, p, _)| (m.clone(), path_of(p).to_string()))
            .collect();
        // Job BEFORE Secret (mutation 22), then the pod wait, then the attach.
        assert_eq!(
            seq[0],
            (
                "POST".into(),
                "/apis/batch/v1/namespaces/kubeclaw/jobs".into()
            )
        );
        assert_eq!(
            seq[1],
            ("POST".into(), "/api/v1/namespaces/kubeclaw/secrets".into())
        );
        assert!(seq.iter().any(|(m, p)| m == "GET" && p.ends_with("/pods")));
        assert!(
            seq.iter().any(|(_, p)| p.contains("/attach")),
            "the attach was attempted"
        );
        // The Secret is owned by the Job: kind/name/uid from the create RESPONSE, controller false, no blockOwnerDeletion.
        let secret: Value = serde_json::from_slice(&s[1].2).unwrap();
        assert_eq!(secret["metadata"]["name"], bg_secret_name(tid()));
        assert_eq!(secret["metadata"]["ownerReferences"][0]["uid"], "job-uid-1");
        assert_eq!(
            secret["metadata"]["ownerReferences"][0]["name"],
            bg_job_name(tid())
        );
        assert_eq!(
            secret["metadata"]["ownerReferences"][0]["controller"],
            false
        );
        assert!(secret["metadata"]["ownerReferences"][0]
            .get("blockOwnerDeletion")
            .is_none());
        assert_eq!(secret["stringData"]["delegation"], "deleg");
        let staged = secret["stringData"]["token"]
            .as_str()
            .expect("the broker token is staged");
        // `start_bg` mints with `background_token_ttl(deadline_seconds)` (14 400 + 60 s), not the foreground ttl.
        let remaining =
            ring.verify(staged).expect("a token of this ring").exp - chrono::Utc::now().timestamp();
        assert!(
            (remaining - (14_400 + 60)).abs() <= 5,
            "exp is the effective deadline + 60 s, got {remaining}"
        );
        // The Job body: labels, TTL, the effective deadline.
        let job: Value = serde_json::from_slice(&s[0].2).unwrap();
        assert_eq!(job["spec"]["activeDeadlineSeconds"], 14_400);
        assert_eq!(job["metadata"]["labels"]["kubeclaw.io/task-id"], TASK);
        // "fed" is patched ONLY after a successful stdin write: none was issued here (mutation 21).
        assert!(
            !s.iter().any(|(m, _, _)| m == "PATCH"),
            "no fed PATCH before/without the stdin write"
        );
        // Nothing was deleted by the runner (only the reaper deletes, D7).
        assert!(!s.iter().any(|(m, _, _)| m == "DELETE"));
    }

    /// The background start mints through `mint_job_with_services`: descriptors and `pri` are signed in, the token lives
    /// deadline + 60 s while `svc_exp` is capped at `SERVICE_TOKEN_MAX_TTL`, and service names never reach `creds`.
    #[tokio::test]
    async fn start_bg_token_carries_the_descriptors_pri_and_caps_only_the_descriptors_at_fifteen_minutes(
    ) {
        let (client, seen) = route_client(|method, path, body| match (method, path_of(path)) {
            ("POST", p) if p.ends_with("/jobs") => {
                let mut j: Value = serde_json::from_slice(body).unwrap();
                j["metadata"]["uid"] = json!("job-uid-1");
                (201, j.to_string())
            }
            ("POST", p) if p.ends_with("/secrets") => {
                (201, String::from_utf8_lossy(body).to_string())
            }
            ("GET", p) if p.ends_with("/pods") => {
                (200, pod_list(vec![pod_json("Running", running())]))
            }
            _ => (500, status_json(500)),
        });
        let ring = KeyRing::generate("k1");
        let mut req = start_req();
        req.tool.credentials = vec!["crm".to_string()];
        let d = kubeclaw_broker::token::SvcDescriptor {
            id: uuid::Uuid::new_v4(),
            owner: Some(req.principal.0),
            host: "crm.acme.test".to_string(),
            port: 443,
            path_prefix: String::new(),
            position: kubeclaw_broker::token::ServicePosition::Bearer,
            secret: kubeclaw_broker::token::SvcSecret::Managed {
                key: "k".to_string(),
            },
            template: true,
        };
        req.services.descriptors.push(d.clone());
        req.services.service_ids.push("crm".to_string());
        req.services.envs.insert(
            "KUBECLAW_SERVICE_CRM_URL".to_string(),
            format!("http://broker.test:8443/s/{}", d.id),
        );
        let _ = runner_with(client, ring.clone())
            .start_background(&req)
            .await;
        let s = seen.lock().unwrap().clone();
        let secret: Value = serde_json::from_slice(
            &s.iter()
                .find(|(m, p, _)| m == "POST" && path_of(p).ends_with("/secrets"))
                .expect("the token Secret was created")
                .2,
        )
        .unwrap();
        let claims = ring
            .verify(
                secret["stringData"]["token"]
                    .as_str()
                    .expect("a staged token"),
            )
            .unwrap();
        assert_eq!(claims.svc, vec![d]);
        assert_eq!(claims.pri, req.principal.0.to_string());
        assert!(
            claims.creds.is_empty(),
            "service names are not credentials: {:?}",
            claims.creds
        );
        let now = chrono::Utc::now().timestamp();
        let remaining = claims.exp - now;
        assert!(
            (remaining - (req.deadline_seconds as i64 + 60)).abs() <= 5,
            "the token lives deadline + 60 s, not 15 minutes: {remaining}"
        );
        assert!(
            req.deadline_seconds > 900,
            "the fixture must outlive the descriptor cap"
        );
        let svc_remaining = claims.svc_exp - now;
        assert!(
            (svc_remaining - 900).abs() <= 5,
            "only the descriptors are capped at 15 minutes: {svc_remaining}"
        );
    }

    #[tokio::test]
    async fn mark_fed_patches_the_fed_annotation_and_a_failed_patch_is_an_error() {
        let job_body = json!({"apiVersion": "batch/v1", "kind": "Job", "metadata": {"name": bg_job_name(tid())}}).to_string();
        let (client, seen) = route_client(move |method, path, _| match (method, path_of(path)) {
            ("PATCH", p) if p.ends_with(&bg_job_name(tid())) => (200, job_body.clone()),
            _ => (404, status_json(404)),
        });
        runner(client)
            .mark_fed(&bg_job_name(tid()))
            .await
            .expect("a 200 is success");
        let s = seen.lock().unwrap().clone();
        assert_eq!(s.len(), 1);
        let body: Value = serde_json::from_slice(&s[0].2).unwrap();
        assert_eq!(body["metadata"]["annotations"][FED_ANNOTATION], "true");
        // A failed PATCH is an Err (`start_bg` maps it to a Failed start: the safe direction, risk 198).
        let (client, _) = route_client(|_, _, _| (500, status_json(500)));
        assert!(runner(client).mark_fed(&bg_job_name(tid())).await.is_err());
    }

    #[tokio::test]
    async fn a_job_create_rejection_is_a_failed_start_not_an_error_and_no_secret_is_created() {
        for code in [422u16, 500, 403] {
            let (client, seen) =
                route_client(move |method, path, _| match (method, path_of(path)) {
                    ("POST", p) if p.ends_with("/jobs") => (code, status_json(code)),
                    _ => (404, status_json(404)),
                });
            // An invalid label value (a tool named `_x` / longer than 63 characters) is refused by the apiserver with 422.
            let out = runner(client)
                .start_background(&start_req())
                .await
                .expect("never an Err for an apiserver refusal");
            assert!(
                matches!(
                    out,
                    crate::jobs::StartOutcome::Failed(JobResult::Error { exit_code: 1, .. })
                ),
                "{code}"
            );
            let s = seen.lock().unwrap();
            assert_eq!(s.len(), 1, "{code}: only the Job create was attempted");
            assert!(!s.iter().any(|(_, p, _)| p.contains("/secrets")));
        }
    }

    #[tokio::test]
    async fn a_secret_create_failure_leaves_the_job_to_the_reaper() {
        let (client, seen) = route_client(|method, path, body| match (method, path_of(path)) {
            ("POST", p) if p.ends_with("/jobs") => {
                let mut j: Value = serde_json::from_slice(body).unwrap();
                j["metadata"]["uid"] = json!("u");
                (201, j.to_string())
            }
            ("POST", p) if p.ends_with("/secrets") => (500, status_json(500)),
            _ => (404, status_json(404)),
        });
        let out = runner(client).start_background(&start_req()).await.unwrap();
        assert!(matches!(out, crate::jobs::StartOutcome::Failed(_)));
        // A JobCleanupGuard would delete from a detached task on Drop: give any such task time to run.
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
        let s = seen.lock().unwrap();
        assert!(
            !s.iter().any(|(m, _, _)| m == "DELETE"),
            "no delete issued by the runner: no JobCleanupGuard (mutation 9)"
        );
    }

    #[tokio::test]
    async fn observe_maps_404_to_missing_and_any_other_api_error_to_err() {
        let (client, _) = route_client(|_, _, _| (404, status_json(404)));
        assert_eq!(
            runner(client).observe_background(tid()).await.unwrap(),
            BgObservation::Missing
        );
        for code in [500u16, 503, 403] {
            let (client, _) = route_client(move |_, _, _| (code, status_json(code)));
            assert!(
                runner(client).observe_background(tid()).await.is_err(),
                "{code}: a failed observation is never a state"
            );
        }
        // The Job exists but the pod LIST fails: also an Err (never Pending / PodLost).
        let job_body = json!({"apiVersion": "batch/v1", "kind": "Job", "metadata": {"name": bg_job_name(tid()), "uid": "job-uid-1"}, "spec": {"template": {"spec": {"containers": []}}}}).to_string();
        let (client, _) = route_client(move |method, path, _| match (method, path_of(path)) {
            ("GET", p) if p.ends_with("/pods") => (500, status_json(500)),
            ("GET", _) => (200, job_body.clone()),
            _ => (404, status_json(404)),
        });
        assert!(runner(client).observe_background(tid()).await.is_err());
        // Positive control: Job + a running fed pod -> Running{fed:true}.
        let job_body = json!({"apiVersion": "batch/v1", "kind": "Job", "metadata": {"name": bg_job_name(tid()), "uid": "job-uid-1", "annotations": {"kubeclaw.io/fed": "true"}}, "spec": {"template": {"spec": {"containers": []}}}}).to_string();
        let (client, _) = route_client(move |method, path, _| match (method, path_of(path)) {
            ("GET", p) if p.ends_with("/pods") => {
                (200, pod_list(vec![pod_json("Running", running())]))
            }
            ("GET", _) => (200, job_body.clone()),
            _ => (404, status_json(404)),
        });
        assert_eq!(
            runner(client).observe_background(tid()).await.unwrap(),
            BgObservation::Running { fed: true }
        );
    }

    fn collect_job_body() -> String {
        json!({"apiVersion": "batch/v1", "kind": "Job", "metadata": {"name": bg_job_name(tid()), "uid": "job-uid-1"}}).to_string()
    }

    #[tokio::test]
    async fn collect_reads_the_tool_container_log_with_limit_bytes_one_past_the_cap() {
        let (client, seen) = route_client(|method, path, _| match (method, path_of(path)) {
            ("GET", p) if p.contains("/jobs/") => (200, collect_job_body()),
            ("GET", p) if p.ends_with("/pods") => (
                200,
                pod_list(vec![pod_json(
                    "Succeeded",
                    terminated(0, "Completed", true),
                )]),
            ),
            ("GET", p) if p.ends_with("/log") => (200, r#"{"echoed": 1}"#.to_string()),
            _ => (404, status_json(404)),
        });
        let res = runner(client).collect_background(tid()).await.unwrap();
        assert_eq!(res, JobResult::Ok(json!({"echoed": 1})));
        {
            // Scoped: a MutexGuard held across the later `.await`s is clippy::await_holding_lock.
            let s = seen.lock().unwrap();
            let log = s
                .iter()
                .find(|(_, p, _)| path_of(p).ends_with("/log"))
                .expect("a log read");
            assert!(
                log.1.contains("limitBytes=8388609"),
                "LIMIT + 1 (mutation 16): {}",
                log.1
            );
            assert!(log.1.contains("container=tool"), "{}", log.1);
        }
        // A log that is gone with its pod (404) is a definitive failed result; a 500 is an Err (retried next poll).
        let (client, _) = route_client(|method, path, _| match (method, path_of(path)) {
            ("GET", p) if p.contains("/jobs/") => (200, collect_job_body()),
            ("GET", p) if p.ends_with("/pods") => (
                200,
                pod_list(vec![pod_json(
                    "Succeeded",
                    terminated(0, "Completed", true),
                )]),
            ),
            _ => (404, status_json(404)),
        });
        assert_eq!(
            runner(client).collect_background(tid()).await.unwrap(),
            JobResult::Error {
                exit_code: 1,
                stderr_tail: "the tool could not be run".into()
            }
        );
        let (client, _) = route_client(|method, path, _| match (method, path_of(path)) {
            ("GET", p) if p.contains("/jobs/") => (200, collect_job_body()),
            ("GET", p) if p.ends_with("/pods") => (
                200,
                pod_list(vec![pod_json(
                    "Succeeded",
                    terminated(0, "Completed", true),
                )]),
            ),
            _ => (500, status_json(500)),
        });
        assert!(runner(client).collect_background(tid()).await.is_err());
    }

    #[tokio::test]
    async fn delete_uses_background_propagation_and_maps_404_to_not_found() {
        let ok = json!({"kind": "Status", "apiVersion": "v1", "metadata": {}, "status": "Success"})
            .to_string();
        let (client, seen) = route_client(move |method, path, _| match (method, path_of(path)) {
            ("DELETE", p) if p.ends_with(&bg_job_name(tid())) => (200, ok.clone()),
            _ => (404, status_json(404)),
        });
        assert_eq!(
            runner(client).delete_background(tid()).await.unwrap(),
            crate::jobs::DeleteOutcome::Deleted
        );
        let body: Value = serde_json::from_slice(&seen.lock().unwrap()[0].2).unwrap();
        assert_eq!(body["propagationPolicy"], "Background");
        let (client, _) = route_client(|_, _, _| (404, status_json(404)));
        assert_eq!(
            runner(client).delete_background(tid()).await.unwrap(),
            crate::jobs::DeleteOutcome::NotFound
        );
        let (client, _) = route_client(|_, _, _| (500, status_json(500)));
        assert!(
            runner(client).delete_background(tid()).await.is_err(),
            "a 500 is an error, not 'deleted'"
        );
    }

    #[test]
    fn the_background_broker_token_lives_the_effective_deadline_plus_sixty_seconds_with_no_clamp() {
        let ring = KeyRing::generate("k1");
        for deadline in [1u64, 60, 86_400, 604_800] {
            let ttl = background_token_ttl(deadline);
            assert_eq!(
                ttl,
                Duration::from_secs(deadline + 60),
                "deadline {deadline}"
            );
            // `KeyRing::mint` applies no lower clamp: a 7-day + 60 s token mints and verifies as minted.
            let tok = ring.mint(TASK, "user", &[], ttl, &kubeclaw_broker::ScopeClaim::Unscoped).unwrap();
            let remaining = ring.verify(&tok).expect("a multi-hour token verifies").exp
                - chrono::Utc::now().timestamp();
            assert!(
                (remaining - (deadline as i64 + 60)).abs() <= 3,
                "deadline {deadline}: exp is deadline + 60 s, got {remaining}"
            );
        }
        // The foreground ttl (timeout + 15 s) is a different, much shorter number.
        assert_ne!(
            background_token_ttl(3600),
            Duration::from_secs(3600) + TIMEOUT_SLACK
        );
    }

    // ----- S6/S18: sandbox Jobs through the runner -----

    pub(in crate::jobs::k8s) fn sandbox_tool(network: crate::jobs::SandboxNetwork) -> ToolManifestRow {
        let mut t = tool();
        t.name = "sandbox-box".into();
        t.background_deadline_seconds = None;
        t.exec = Some(json!({"argv": ["/bin/true"]}));
        t.sandbox = Some(crate::jobs::SandboxJob {
            name: "box".into(),
            network,
            egress_name: "sandbox:box".into(),
            runtime_class: None,
            work_mib: 64,
        });
        t
    }

    /// The token a runner staged in the Secret it created.
    fn staged_token(seen: &Seen) -> String {
        let seen = seen.lock().unwrap();
        let (_, _, body) = seen.iter().find(|(m, p, _)| m == "POST" && path_of(p).ends_with("/secrets")).expect("a Secret was created");
        let v: Value = serde_json::from_slice(body).unwrap();
        v["stringData"]["token"].as_str().expect("the Secret carries a token").to_string()
    }

    /// Every Job token names its Job: `jid` equals the workload, and the plain Job type is used for an unscoped call, on the foreground
    /// path (a tool Job and a per-call sandbox Job) and on the background path (the task id).
    #[tokio::test]
    async fn job_tokens_carry_jid_equal_to_workload_and_the_job_typ() {
        let who = || PrincipalId(uuid::Uuid::new_v4());
        let cases: Vec<(&str, uuid::Uuid)> = vec![("foreground", uuid::Uuid::from_u128(0x5a5a)), ("sandbox", uuid::Uuid::from_u128(0x5a5a)), ("background", tid().0)];
        for (path, want) in cases {
            let (client, seen) = created_api();
            let r = runner(client);
            match path {
                "foreground" => {
                    let _ = r.attempt(&tool(), &inv(), &who(), &[], None, None).await;
                }
                "sandbox" => {
                    let mut i = inv();
                    i.tool = "sandbox-box".into();
                    let _ = r.attempt(&sandbox_tool(crate::jobs::SandboxNetwork::Broker), &i, &who(), &[], None, None).await;
                }
                _ => {
                    let _ = r.start_background(&start_req()).await;
                }
            }
            let claims = r.keyring.verify(&staged_token(&seen)).unwrap_or_else(|e| panic!("{path}: {e:?}"));
            assert_eq!(claims.typ, "broker-job", "{path}");
            assert_eq!(claims.jid, want.to_string(), "{path}");
            assert_eq!(claims.workload, claims.jid, "{path}");
        }
    }

    /// A token-bearing Job needs the id its registration used: with none, nothing is created and no token exists.
    #[tokio::test]
    async fn the_runner_refuses_a_token_bearing_job_without_an_id() {
        let (client, seen) = created_api();
        let mut i = inv();
        i.job_id = None;
        let res = runner(client).attempt(&tool(), &i, &PrincipalId(uuid::Uuid::new_v4()), &[], None, None).await.unwrap();
        assert_eq!(res, JobResult::Error { exit_code: 1, stderr_tail: crate::task::background_text::TOOL_COULD_NOT_BE_RUN.into() });
        assert!(seen.lock().unwrap().is_empty(), "nothing is sent to the apiserver: {:?}", seen.lock().unwrap());
        // A sandbox row on the plain broker network carries a token too, so it is refused the same way.
        let (client, seen) = created_api();
        let mut i = inv();
        i.job_id = None;
        let res = runner(client).attempt(&sandbox_tool(crate::jobs::SandboxNetwork::Broker), &i, &PrincipalId(uuid::Uuid::new_v4()), &[], None, None).await.unwrap();
        assert!(matches!(res, JobResult::Error { .. }), "{res:?}");
        assert!(seen.lock().unwrap().iter().all(|(_, p, _)| !path_of(p).ends_with("/jobs") && !path_of(p).ends_with("/secrets")), "{:?}", seen.lock().unwrap());
    }

    fn created_api() -> (kube::Client, Seen) {
        route_client(|method, path, _| match (method, path_of(path)) {
            ("POST", p) if p.ends_with("/jobs") => (201, json!({"metadata": {"name": "j", "uid": "u-1"}}).to_string()),
            ("POST", p) if p.ends_with("/secrets") => (201, "{}".to_string()),
            ("GET", p) if p.ends_with("/networkpolicies/kubeclaw-sandbox-deny") => (200, policy_body()),
            _ => (404, status_json(404)),
        })
    }

    fn policy_body() -> String {
        json!({"apiVersion": "networking.k8s.io/v1", "kind": "NetworkPolicy", "metadata": {"name": "kubeclaw-sandbox-deny"}, "spec": {"podSelector": {}}}).to_string()
    }

    /// Like `created_api` but the base deny policy does not exist.
    fn created_api_without_policy() -> (kube::Client, Seen) {
        route_client(|method, path, _| match (method, path_of(path)) {
            ("POST", p) if p.ends_with("/jobs") => (201, json!({"metadata": {"name": "j", "uid": "u-1"}}).to_string()),
            ("POST", p) if p.ends_with("/secrets") => (201, "{}".to_string()),
            _ => (404, status_json(404)),
        })
    }

    pub(in crate::jobs::k8s) fn posted_job(seen: &Seen) -> Option<Value> {
        let seen = seen.lock().unwrap();
        seen.iter()
            .find(|(m, p, _)| m == "POST" && path_of(p).ends_with("/jobs"))
            .map(|(_, _, b)| serde_json::from_slice(b).unwrap())
    }

    pub(in crate::jobs::k8s) fn touched_secrets(seen: &Seen) -> bool {
        seen.lock().unwrap().iter().any(|(_, p, _)| path_of(p).contains("/secrets"))
    }

    #[tokio::test]
    async fn a_none_sandbox_creates_no_token_secret_and_deletes_none() {
        let (client, seen) = created_api();
        let t = sandbox_tool(crate::jobs::SandboxNetwork::None);
        let r = runner(client);
        // Credentials, delegation and identity passed by a confused caller are ignored.
        let _ = r.attempt(&t, &inv(), &PrincipalId(uuid::Uuid::new_v4()), &[], Some("d"), Some("i")).await;
        // The cleanup guard's spawned deletes: poll until the Job DELETE is observed (a positive control that the guard ran).
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !seen.lock().unwrap().iter().any(|(m, p, _)| m == "DELETE" && path_of(p).contains("/jobs/")) {
            assert!(std::time::Instant::now() < deadline, "the Job DELETE was never sent: {:?}", seen.lock().unwrap());
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let job = posted_job(&seen).expect("a Job was created");
        assert!(!job.to_string().contains("kubeclaw-tool-token"), "{job}");
        assert!(!touched_secrets(&seen), "no Secret create, no Secret delete: {:?}", seen.lock().unwrap().iter().map(|(m, p, _)| format!("{m} {p}")).collect::<Vec<_>>());
        let pod = &job["spec"]["template"]["spec"];
        assert_eq!(pod["runtimeClassName"], serde_json::Value::Null);
    }

    #[tokio::test]
    async fn a_none_sandbox_is_refused_by_the_runner_itself_while_the_policy_is_missing() {
        let log = global_log();
        let (client, seen) = created_api_without_policy();
        let r = runner(client);
        let mut t = sandbox_tool(crate::jobs::SandboxNetwork::None);
        t.name = "sandbox-readyprobe-fg".into();
        t.sandbox.as_mut().unwrap().name = "readyprobe-fg".into();
        t.sandbox.as_mut().unwrap().egress_name = "sandbox:readyprobe-fg".into();
        let res = r.attempt(&t, &inv(), &PrincipalId(uuid::Uuid::new_v4()), &[], None, None).await.unwrap();
        assert_eq!(res, JobResult::Error { exit_code: 1, stderr_tail: crate::jobs::SANDBOX_POLICY_MISSING.into() });
        assert!(posted_job(&seen).is_none(), "no Job POST");
        // Background path, same runner (the negative answer is cached, which is fine: still not ready).
        let mut req = start_req();
        req.tool = t.clone();
        assert!(matches!(r.start_background(&req).await.unwrap(), StartOutcome::Failed(_)));
        assert!(posted_job(&seen).is_none(), "no Job POST from start_background either");
        assert!(!touched_secrets(&seen));
        let text = String::from_utf8_lossy(&log.0.lock().unwrap()).to_string();
        assert!(
            text.lines().any(|l| l.contains("ERROR") && l.contains("sandbox network policy missing; refusing a network: none sandbox Job") && l.contains("sandbox-readyprobe-fg")),
            "{text}"
        );
        // A broker row is unaffected by the missing policy.
        let (client, seen) = created_api_without_policy();
        let r = runner(client);
        let b = sandbox_tool(crate::jobs::SandboxNetwork::Broker);
        let _ = r.attempt(&b, &inv(), &PrincipalId(uuid::Uuid::new_v4()), &[], None, None).await;
        assert!(posted_job(&seen).is_some(), "a broker row still creates its Job");
    }

    #[tokio::test]
    async fn broker_and_profile_sandboxes_still_mint_and_create_the_token_secret() {
        // `Profile` is refused at spawn without a binding, so only `broker` reaches the apiserver here; the `profile` Job's
        // token volume is pinned in `sandbox_tests`.
        let (client, seen) = created_api();
        let t = sandbox_tool(crate::jobs::SandboxNetwork::Broker);
        let r = runner(client);
        let _ = r.attempt(&t, &inv(), &PrincipalId(uuid::Uuid::new_v4()), &[], None, None).await;
        let job = posted_job(&seen).expect("a Job was created");
        assert!(seen.lock().unwrap().iter().any(|(m, p, _)| m == "POST" && path_of(p).ends_with("/secrets")));
        assert_eq!(job["spec"]["template"]["spec"]["volumes"][0]["name"], "token");
        assert_eq!(job["spec"]["template"]["metadata"]["labels"]["kubeclaw.io/workload"], "true");
        assert!(job["spec"]["template"]["metadata"]["labels"].get("kubeclaw.io/egress-profile").is_none());
    }

    #[tokio::test]
    async fn a_profile_sandbox_with_no_binding_is_refused_before_anything_is_created() {
        let t = sandbox_tool(crate::jobs::SandboxNetwork::Profile);
        // No profiles at all, and a profile bound to a TOOL of the same bare name: neither satisfies `sandbox:box`.
        for profiles in [None, Some(profiles_for("box", &t.image))] {
            let (client, seen) = created_api();
            let r = match &profiles {
                Some(p) => egress_runner(client, p),
                None => runner(client),
            };
            assert_eq!(JobRunner::egress_gate(&r, &t), crate::egress::EgressGate::Missing);
            let res = r.attempt(&t, &inv(), &PrincipalId(uuid::Uuid::new_v4()), &[], None, None).await.unwrap();
            match res {
                JobResult::Error { stderr_tail, .. } => {
                    assert_eq!(stderr_tail, crate::jobs::SANDBOX_REFUSED, "the model-facing text is the fixed refusal marker; the cause is logged")
                }
                other => panic!("expected a refusal, got {other:?}"),
            }
            assert!(seen.lock().unwrap().is_empty(), "nothing was sent to the apiserver");
            // The operator-facing cause is the clear one (logged at ERROR by tool_job_failed).
            let e = r.egress_for_scope(&r.egress_snapshot(), &t, &kubeclaw_broker::ScopeClaim::Unscoped, None).await.unwrap_err().to_string();
            assert!(e.contains("sandbox 'box' has network: profile but no egress profile binds 'sandbox:box'"), "{e}");
        }
    }

    /// A registry tool that declares `network: "profile"` is refused by the runner itself when no binding names it (the turn layer
    /// refuses first): the model sees the clear reason, nothing reaches the apiserver. Bound, it runs under the profile; undeclared and
    /// unbound, it runs exactly as before (no profile label).
    #[tokio::test]
    async fn a_tool_declaring_network_profile_with_no_binding_is_refused_before_anything_is_created() {
        let mut t = tool();
        t.network = Some(kubeclaw_store::registry::ToolNetwork::Profile);
        // No profiles at all, and a profile that binds another tool only.
        for profiles in [None, Some(profiles_for("other_tool", &t.image))] {
            let (client, seen) = created_api();
            let r = match &profiles {
                Some(p) => egress_runner(client, p),
                None => runner(client),
            };
            assert_eq!(JobRunner::egress_gate(&r, &t), crate::egress::EgressGate::Missing);
            let res = r.attempt(&t, &inv(), &PrincipalId(uuid::Uuid::new_v4()), &[], None, None).await.unwrap();
            assert_eq!(
                res,
                JobResult::Error { exit_code: 1, stderr_tail: crate::egress::unbound_message(&t.name) },
                "the model sees why"
            );
            assert!(seen.lock().unwrap().is_empty(), "nothing was sent to the apiserver");
        }
        // Control: bound, the Job carries the profile label.
        let (client, seen) = created_api();
        let r = egress_runner(client, &profiles_for(&t.name, &t.image));
        let _ = r.attempt(&t, &inv(), &PrincipalId(uuid::Uuid::new_v4()), &[], None, None).await;
        let job = posted_job(&seen).expect("a bound declaring tool creates its Job");
        assert!(job["spec"]["template"]["metadata"]["labels"].get("kubeclaw.io/egress-profile").is_some(), "{job}");
        // Control: the same tool undeclared and unbound runs as before, with no profile label.
        let (client, seen) = created_api();
        let r = runner(client);
        let mut plain = t.clone();
        plain.network = None;
        assert_eq!(JobRunner::egress_gate(&r, &plain), crate::egress::EgressGate::Unbound);
        let _ = r.attempt(&plain, &inv(), &PrincipalId(uuid::Uuid::new_v4()), &[], None, None).await;
        let job = posted_job(&seen).expect("an undeclared tool creates its Job");
        assert!(job["spec"]["template"]["metadata"]["labels"].get("kubeclaw.io/egress-profile").is_none(), "{job}");
    }

    /// A scoped call of a declaring tool with no binding is refused for the missing binding, not as a profile pod: there is no pod.
    #[tokio::test]
    async fn a_scoped_declaring_tool_without_a_binding_is_refused_as_missing_not_as_a_profile_pod() {
        let scoped = kubeclaw_broker::ScopeClaim::Scoped {
            root: uuid::Uuid::new_v4(),
            scope: std::sync::Arc::new(kubeclaw_broker::TargetScope::parse(&json!({"targets": [{"host": "a.example.test"}]})).unwrap()),
        };
        let mut t = tool();
        t.network = Some(kubeclaw_store::registry::ToolNetwork::Profile);
        let (client, _seen) = created_api();
        let r = runner(client);
        let e = r.egress_for_scope(&r.egress_snapshot(), &t, &scoped, None).await.unwrap_err();
        assert!(matches!(e, super::super::egress::EgressRefusal::Missing(_)), "{e}");
        assert_eq!(e.to_string(), crate::egress::unbound_message(&t.name));
    }

    #[tokio::test]
    async fn egress_for_scope_refuses_a_profile_pod_when_policies_are_off() {
        let scoped = kubeclaw_broker::ScopeClaim::Scoped {
            root: uuid::Uuid::new_v4(),
            scope: std::sync::Arc::new(kubeclaw_broker::TargetScope::parse(&json!({"targets": [{"host": "a.example.test"}]})).unwrap()),
        };
        let unscoped = kubeclaw_broker::ScopeClaim::Unscoped;
        // a bound sandbox, and a bound registry tool: both are refused for a scoped call with the typed error, and pass unscoped
        let sb = sandbox_tool(crate::jobs::SandboxNetwork::Profile);
        let bound_sb = profiles_for(&sb.sandbox.as_ref().unwrap().egress_name, &sb.image);
        let reg = tool();
        let bound_reg = profiles_for(&reg.name, &reg.image);
        for (t, profiles) in [(&sb, &bound_sb), (&reg, &bound_reg)] {
            let (client, _seen) = created_api();
            let r = egress_runner(client, profiles);
            let e = r.egress_for_scope(&r.egress_snapshot(), t, &scoped, None).await.unwrap_err();
            assert!(matches!(e, super::super::egress::EgressRefusal::GateOff(_)), "{e}");
            assert!(e.to_string().contains("target scope"), "{e}");
            assert!(r.egress_for_scope(&r.egress_snapshot(), t, &unscoped, None).await.unwrap().profile().is_some(), "unscoped is untouched");
        }
        // a profile-less tool and a broker sandbox are unaffected by a scope
        let (client, _seen) = created_api();
        let r = runner(client);
        assert!(r.egress_for_scope(&r.egress_snapshot(), &reg, &scoped, None).await.unwrap().profile().is_none());
        let b = sandbox_tool(crate::jobs::SandboxNetwork::Broker);
        assert!(r.egress_for_scope(&r.egress_snapshot(), &b, &scoped, None).await.unwrap().profile().is_none());
    }

    /// Both runner paths refuse a scoped invocation of a profile sandbox themselves (the turn gate is the first lock): no Job, no Secret.
    #[tokio::test]
    async fn a_scoped_invocation_of_a_profile_sandbox_is_refused_by_both_runner_paths() {
        let scoped = kubeclaw_broker::ScopeClaim::Scoped {
            root: uuid::Uuid::new_v4(),
            scope: std::sync::Arc::new(kubeclaw_broker::TargetScope::parse(&json!({"targets": [{"host": "a.example.test"}]})).unwrap()),
        };
        let t = sandbox_tool(crate::jobs::SandboxNetwork::Profile);
        let bound = profiles_for(&t.sandbox.as_ref().unwrap().egress_name, &t.image);
        let mut i = inv();
        i.scope = scoped;
        // foreground
        let (client, seen) = created_api();
        let r = egress_runner(client, &bound);
        match r.attempt(&t, &i, &PrincipalId(uuid::Uuid::new_v4()), &[], None, None).await.unwrap() {
            JobResult::Error { stderr_tail, .. } => assert_eq!(stderr_tail, crate::jobs::SANDBOX_REFUSED),
            other => panic!("expected a refusal, got {other:?}"),
        }
        assert!(posted_job(&seen).is_none() && !touched_secrets(&seen), "foreground created nothing");
        // background
        let (client, seen) = created_api();
        let r = egress_runner(client, &bound);
        let mut req = start_req();
        req.tool = t.clone();
        req.inv = i.clone();
        assert!(matches!(r.start_background(&req).await.unwrap(), StartOutcome::Failed(_)));
        assert!(posted_job(&seen).is_none() && !touched_secrets(&seen), "background created nothing");
        // control: the same runner and an unscoped invocation does create its Job
        let (client, seen) = created_api();
        let r = egress_runner(client, &bound);
        let _ = r.attempt(&t, &inv(), &PrincipalId(uuid::Uuid::new_v4()), &[], None, None).await;
        assert!(posted_job(&seen).is_some(), "unscoped control creates its Job");
    }

    #[tokio::test]
    async fn none_and_broker_sandboxes_never_apply_a_profile_even_one_bound_to_their_row_or_tool_name() {
        for network in [crate::jobs::SandboxNetwork::Broker, crate::jobs::SandboxNetwork::None] {
            let (client, seen) = created_api();
            let t = sandbox_tool(network);
            let r = egress_runner(client, &profiles_for("box", &t.image));
            assert!(r.egress_for_scope(&r.egress_snapshot(), &t, &kubeclaw_broker::ScopeClaim::Unscoped, None).await.unwrap().profile().is_none());
            assert_eq!(JobRunner::egress_gate(&r, &t), crate::egress::EgressGate::Unbound);
            let _ = r.attempt(&t, &inv(), &PrincipalId(uuid::Uuid::new_v4()), &[], None, None).await;
            let job = posted_job(&seen).expect("a Job was created");
            assert!(job["spec"]["template"]["metadata"]["labels"].get("kubeclaw.io/egress-profile").is_none(), "{network:?}");
            assert_eq!(job["spec"]["template"]["spec"]["dnsPolicy"], "None", "{network:?}");
        }
    }

    #[tokio::test]
    async fn a_none_sandbox_with_credentials_uses_or_services_is_refused_before_anything_is_sent() {
        let (client, seen) = created_api();
        let r = runner(client);
        let mut t = sandbox_tool(crate::jobs::SandboxNetwork::None);
        t.uses.attachments = true;
        t.credentials = vec!["web".into()];
        let who = PrincipalId(uuid::Uuid::new_v4());
        let res = r.attempt(&t, &inv(), &who, &[], None, None).await.unwrap();
        assert_eq!(res, JobResult::Error { exit_code: 1, stderr_tail: crate::jobs::SANDBOX_REFUSED.into() });
        let mut grant = crate::jobs::ServiceGrant::default();
        grant.envs.insert("SVC_URL".into(), "http://s".into());
        let t2 = sandbox_tool(crate::jobs::SandboxNetwork::None);
        let res = r.attempt_with(&t2, &inv(), &who, &[], None, None, &grant).await.unwrap();
        assert!(matches!(res, JobResult::Error { .. }));
        let mut t3 = sandbox_tool(crate::jobs::SandboxNetwork::Broker);
        t3.exec = None;
        assert!(matches!(r.attempt(&t3, &inv(), &who, &[], None, None).await.unwrap(), JobResult::Error { .. }));
        let mut req = start_req();
        req.tool = t;
        assert!(matches!(r.start_background(&req).await.unwrap(), StartOutcome::Failed(_)));
        assert!(seen.lock().unwrap().is_empty(), "nothing reached the apiserver");
    }

    fn policy_api(code: u16) -> (kube::Client, Seen) {
        route_client(move |method, path, _| match (method, path_of(path)) {
            ("GET", p) if p.ends_with("/networkpolicies/kubeclaw-sandbox-deny") => {
                if code == 200 {
                    (200, json!({"apiVersion": "networking.k8s.io/v1", "kind": "NetworkPolicy", "metadata": {"name": "kubeclaw-sandbox-deny"}, "spec": {"podSelector": {}}}).to_string())
                } else {
                    (code, status_json(code))
                }
            }
            _ => (404, status_json(404)),
        })
    }

    #[tokio::test]
    async fn the_runner_reads_the_deny_policy_once_per_thirty_seconds() {
        for (code, want) in [(200, true), (404, false), (500, false), (403, false)] {
            let (client, seen) = policy_api(code);
            let r = runner(client);
            assert_eq!(r.sandbox_network_ready().await, want, "status {code}");
            assert_eq!(r.sandbox_network_ready().await, want, "status {code} (cached)");
            let gets = seen.lock().unwrap().iter().filter(|(m, p, _)| m == "GET" && path_of(p).ends_with("/networkpolicies/kubeclaw-sandbox-deny")).count();
            assert_eq!(gets, 1, "status {code}: the second answer comes from the cache");
            assert!(seen.lock().unwrap().iter().all(|(m, _, _)| m == "GET"), "only a get");
        }
    }
}
