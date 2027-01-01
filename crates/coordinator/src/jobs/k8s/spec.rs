//! Job and warm-pod spec builders (`build_job_spec`, `build_warm_pod`) and the sandbox spec tests.

use super::*;
#[cfg(test)]
use super::background::background_tests;

/// The sandbox working directory volume and its mount path (also `HOME`).
const SANDBOX_WORK_VOLUME_NAME: &str = "work";
const SANDBOX_WORK_PATH: &str = "/work";

/// The size of a tool Job's `/tmp` when the manifest does not ask (docs/specs/2026-10-25-v2-tool-scratch.md).
pub(crate) const DEFAULT_SCRATCH_MIB: u32 = 256;

/// The ids a tool Job runs as when its manifest declares no `run_as` (docs/specs/2026-10-27-v2-tool-pod-small.md M5).
pub(crate) const DEFAULT_RUN_AS_ID: u32 = 65532;

/// M7/M8: `None` when the manifest asks for no `/dev/shm`; else `Some(min(shm_mib, ceiling))`. Zero and negative
/// cannot be stored (the column CHECK); they read as "absent" rather than producing a `0Mi` volume.
pub(crate) fn effective_shm_mib(requested: Option<i32>, ceiling: u32) -> Option<u32> {
    let want = requested.and_then(|n| u32::try_from(n).ok()).filter(|n| *n >= 1)?;
    Some(want.min(ceiling))
}

/// S5: `min(scratch_mib.unwrap_or(256), ceiling)`. A ceiling below 256 clamps the default too. Zero and negative cannot be
/// stored (the column CHECK); they read as "absent" rather than producing a `0Mi` limit.
pub(crate) fn effective_scratch_mib(requested: Option<i32>, ceiling: u32) -> u32 {
    let want = requested
        .and_then(|n| u32::try_from(n).ok())
        .filter(|n| *n >= 1)
        .unwrap_or(DEFAULT_SCRATCH_MIB);
    want.min(ceiling)
}

/// The two lifecycle inputs `build_job_spec_with` needs for a background Job.
pub struct BackgroundSpec {
    pub task_id: String,
    pub deadline_seconds: u64,
}

/// The pod-template annotation carrying the egress job id (E3 R1; the flow reader reads it from the pod object).
pub const JOB_ID_ANNOTATION: &str = "kubeclaw.io/job-id";

/// The init containers' fixed resources (requests == limits, so the pod's QoS class never changes).
const WORKSPACE_INIT_CPU: &str = "200m";
const WORKSPACE_INIT_MEMORY: &str = "128Mi";
/// E1: where the executor binary lives in the install image, the emptyDir and its mount, and the copy's destination.
const EXEC_BIN_IN_INIT_IMAGE: &str = "/usr/local/bin/kubeclaw-exec";
const EXEC_VOLUME_NAME: &str = "kubeclaw-exec";
pub(super) const EXEC_MOUNT_PATH: &str = "/.kubeclaw";
const EXEC_INSTALL_DEST: &str = "/.kubeclaw/exec";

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
// ponytail: 16 positional args (namespace, job_id, tool, inv, token secret,
// base_url_envs, dns_ip, init image, attachment bytes, delegation flag,
// identity flag, `bg`, `scratch_max_mib`, `shm_max_mib`, then the already-decided proxy `host:port`, then the
// profile) is the
// honest shape of "every distinct per-call input this JSON needs" -- a params struct would just
// move the same fields one level out with no behavior change. The production
// callers are `attempt_with` (foreground) and `start_bg` (background); the
// 11-argument `build_job_spec` wrapper (tests; passes
// `DEFAULT_TOOL_SCRATCH_MAX_MIB`) is unchanged. Revisit if a params struct
// becomes worth it.
/// How a tool Job's `workspace` emptyDir is sized and filled (only meaningful with `needs_workspace`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceSizing {
    /// No `sizeLimit` and no init container (a background call with no attachments, a warm pod).
    None,
    /// `sizeLimit` = `bytes` (the summed decoded size of this call's attachments) + 1 MiB. `unpack` adds the init
    /// container that receives the attachments; it is false for a foreground call with no attachments, which is bounded
    /// but has nothing to unpack. A call whose attachments are all zero bytes still unpacks (`bytes: 0, unpack: true`).
    Sized { bytes: u64, unpack: bool },
}

impl From<Option<u64>> for WorkspaceSizing {
    /// The pre-C1 meaning: `Some(total)` is a call with attachments (sized and unpacked), `None` is neither.
    fn from(total: Option<u64>) -> Self {
        total.map_or(Self::None, |bytes| Self::Sized { bytes, unpack: true })
    }
}

#[allow(clippy::too_many_arguments)]
fn build_job_json(
    namespace: &str,
    job_id: &str,
    tool: &ToolManifestRow,
    inv: &ToolInvocation,
    token_secret_name: &str,
    base_url_envs: &BTreeMap<String, String>,
    // Task 10 fix: `dnsPolicy`/`dnsConfig` were entirely absent from this
    // spec, which meant every tool Job used Kubernetes' default
    // `ClusterFirst` policy -- resolving hostnames via kube-system's
    // kube-dns. `e2e/manifests/networkpolicy.yaml`'s egress allow-list
    // (matched by `kubeclaw.io/workload: "true"`, set below) only permits
    // DNS to the `restricted-dns` Pod, never to kube-dns, so every tool's
    // attempt to resolve `TOOL_BASE_URL`'s hostname would silently time
    // out -- a gap invisible to `spec_tests` below (they never run a real
    // pod) and only surfaced by actually driving a tool call through a
    // real cluster (this task). `dns_ip` is the restricted-dns Service's
    // ClusterIP, pinned by the operator's install (e2e/manifests/
    // restricted-dns.yaml pins it to 10.96.0.53 for minikube's default
    // service CIDR) -- exactly the same pinned-IP escape hatch
    // e2e/manifests/coordinator.yaml's own NetworkPolicy already uses for
    // the Kubernetes API server, for the identical reason: a pod that
    // cannot resolve names via kube-dns cannot discover this address any
    // other way.
    dns_ip: &str,
    // A14: threaded like dns_ip -- the coordinator's own image
    // reference for the new init container (A5). Unused when
    // `workspace_attachments_total_bytes` is None, so a tool with no
    // attachments this call never references it.
    workspace_init_image: &str,
    // A7/C1: see `WorkspaceSizing`. Sized is the SUMMED DECODED byte size of every attachment this call will feed (already
    // capped by turn::workspace::build_workspace_attachments before this is ever called); `unpack` adds the init
    // container. `workspace_init_image` is unused unless a call unpacks.
    workspace_sizing: WorkspaceSizing,
    // Spec §4.6: true when the per-job Secret carries a `delegation` key.
    delegation_mounted: bool,
    // Spec §3.5: true when the per-job Secret carries an `identity` key.
    identity_mounted: bool,
    // G5c: `Some` makes this a background Job (deterministic name, labels, TTL, the effective deadline).
    bg: Option<&BackgroundSpec>,
    // Spec S4/S5: the operator ceiling on this Job's `/tmp` scratch; the manifest's `scratch_mib` (default 256) is clamped to it.
    scratch_max_mib: u32,
    // M7: the operator ceiling on this Job's `/dev/shm`; the manifest's `shm_mib` is clamped to it.
    // No `shm_mib`, no volume.
    shm_max_mib: u32,
    // H12/T11: `Some("host:port")` when the caller decided to inject the proxy env (see `proxy_for`).
    broker_proxy: Option<&str>,
    // The operator's egress profile for this tool, already resolved (None = today's spec, byte for byte).
    egress: EgressChoice<'_>,
    // Where a sandbox's `/work` comes from.
    work: &crate::jobs::WorkSource,
    // A warm pod carries no token (no credentials with warm, no long-lived tokens), whatever the network mode.
    omit_token: bool,
) -> anyhow::Result<serde_json::Value> {
    let name = match bg {
        Some(b) => format!("kubeclaw-bg-{}", b.task_id),
        None => job_name(&tool.name, &inv.turn_id, job_id),
    };
    let active_deadline = bg.map_or(i64::from(tool.timeout_seconds), |b| {
        b.deadline_seconds as i64
    });
    // A `network: none` sandbox has no token at all (no volume, mounts or env), and only `network: profile` may run under a
    // profile. Decided here too, so a caller that passes more than a sandbox may have is ignored, never obeyed.
    let no_token = sandbox_no_network(tool) || omit_token;
    let (delegation_mounted, identity_mounted, broker_proxy) = if no_token {
        (false, false, None)
    } else {
        (delegation_mounted, identity_mounted, broker_proxy)
    };
    // ... and no gateway or service env either, whatever the caller resolved.
    let no_envs = BTreeMap::new();
    let base_url_envs = if no_token { &no_envs } else { base_url_envs };
    let egress = if tool.sandbox.as_ref().is_some_and(|s| s.network != crate::jobs::SandboxNetwork::Profile) { EgressChoice::None } else { egress };

    let mut volumes = if no_token { Vec::new() } else { vec![serde_json::json!({
        "name": "token",
        // Kubernetes Secret volumes are always root:root-owned; there is no
        // way to change the owning UID, only the *group*, via the pod's
        // `fsGroup` below. 0440 (group-readable) plus `fsGroup` equal
        // to the running gid (`run_as.gid`, default 65532) is the exact combination the broker's
        // own signing-key mount already proved works against a live cluster
        // (e2e/manifests/broker.yaml) — `defaultMode: 0400` here would leave
        // a non-root tool unable to read its own token at all.
        "secret": { "secretName": token_secret_name, "defaultMode": 0o440 }
    })] };
    let mut volume_mounts = if no_token { Vec::new() } else { vec![serde_json::json!({
        "name": "token",
        "mountPath": TOOL_TOKEN_MOUNT_PATH,
        "subPath": "token",
        "readOnly": true
    })] };
    let mut init_containers: Vec<serde_json::Value> = Vec::new();
    // E1: a command-template tool gets the executor installed by an init container that runs FIRST. Same hardened security context
    // and fixed requests == limits as the workspace init container (the pod's QoS class is unchanged); no stdin.
    if tool.exec.is_some() {
        init_containers.push(serde_json::json!({
            "name": super::EXEC_INSTALL_CONTAINER_NAME,
            "image": workspace_init_image,
            "command": [EXEC_BIN_IN_INIT_IMAGE],
            "args": ["install", EXEC_INSTALL_DEST],
            "securityContext": {
                "readOnlyRootFilesystem": true,
                "allowPrivilegeEscalation": false,
                "capabilities": { "drop": ["ALL"] }
            },
            "resources": {
                "requests": { "cpu": WORKSPACE_INIT_CPU, "memory": WORKSPACE_INIT_MEMORY },
                "limits": { "cpu": WORKSPACE_INIT_CPU, "memory": WORKSPACE_INIT_MEMORY }
            },
            "volumeMounts": [
                { "name": EXEC_VOLUME_NAME, "mountPath": EXEC_MOUNT_PATH }
            ]
        }));
    }
    if tool.needs_workspace {
        let mut workspace_volume = serde_json::json!({ "name": "workspace", "emptyDir": {} });
        if let WorkspaceSizing::Sized { bytes: total_bytes, unpack } = workspace_sizing {
            // A7: a backstop, not the authoritative bound -- the
            // coordinator's own pre-Job cap (WORKSPACE_MAX_BYTES) is
            // what's actually enforced before any byte is sent; this
            // is kubelet's own periodic eviction check, insurance on
            // top.
            const SIZE_LIMIT_HEADROOM_BYTES: u64 = 1024 * 1024;
            workspace_volume["emptyDir"]["sizeLimit"] =
                serde_json::json!((total_bytes + SIZE_LIMIT_HEADROOM_BYTES).to_string());
            // R-TA3 (task-2-quality-review.md finding 1): requests == limits
            // on both fields so this container can never downgrade a tool
            // pod's QoS class. Kubernetes computes QoS over EVERY container
            // in the pod, init containers included -- `Guaranteed` requires
            // every one of them to set equal cpu+memory requests/limits. A
            // tool whose own `resources` are deliberately set for
            // `Guaranteed` QoS (the only documented way in this codebase to
            // protect a workload from eviction under memory pressure --
            // e2e/manifests/conduit.yaml's own comment) would otherwise be
            // silently downgraded to `Burstable` the moment this init
            // container is added. Fixed, not derived from `tool.resources`:
            // this container's own workload (decode a stream the
            // coordinator already caps at WORKSPACE_MAX_BYTES, plus a fixed
            // coordinator-binary footprint) has nothing to do with whatever
            // the tool itself declares.
            // C1: a call with no attachments only sizes the volume; there is nothing to unpack, so no init container.
            if unpack {
                init_containers.push(serde_json::json!({
                    "name": super::WORKSPACE_INIT_CONTAINER_NAME,
                    "image": workspace_init_image,
                    "args": ["unpack-workspace", format!("{}/attachments", inv.workspace)],
                    "stdin": true,
                    "stdinOnce": true,
                    "tty": false,
                    "securityContext": {
                        "readOnlyRootFilesystem": true,
                        "allowPrivilegeEscalation": false,
                        "capabilities": { "drop": ["ALL"] }
                    },
                    "resources": {
                        "requests": { "cpu": WORKSPACE_INIT_CPU, "memory": WORKSPACE_INIT_MEMORY },
                        "limits": { "cpu": WORKSPACE_INIT_CPU, "memory": WORKSPACE_INIT_MEMORY }
                    },
                    "volumeMounts": [
                        { "name": "workspace", "mountPath": inv.workspace }
                    ]
                }));
            }
        }
        volumes.push(workspace_volume);
        volume_mounts.push(serde_json::json!({ "name": "workspace", "mountPath": inv.workspace }));
    }

    let mut env: Vec<serde_json::Value> = base_url_envs
        .iter()
        .map(|(k, v)| serde_json::json!({ "name": k, "value": v }))
        .collect();
    if delegation_mounted {
        // The `token` Secret volume already carries the `delegation` key
        // (same Secret object); mount it as its own file.
        volume_mounts.push(serde_json::json!({
            "name": "token",
            "mountPath": TOOL_DELEGATION_MOUNT_PATH,
            "subPath": "delegation",
            "readOnly": true
        }));
        // By reference, never a literal: the token must not appear in the Job spec.
        if tool.uses.llm {
            env.push(delegation_env(LLM_DELEGATION_ENV, token_secret_name));
        }
        if tool.uses.embeddings || tool.uses.chat || tool.uses.attachments || tool.background_reporting {
            env.push(delegation_env(OPERATION_DELEGATION_ENV, token_secret_name));
        }
    }

    if identity_mounted {
        // The same `token` Secret volume carries the `identity` key; mounted as its
        // own file, never as an env var (the file is the contract, spec §3.5).
        volume_mounts.push(serde_json::json!({
            "name": "token",
            "mountPath": TOOL_IDENTITY_MOUNT_PATH,
            "subPath": "identity",
            "readOnly": true
        }));
    }

    // H13/H14/T11: the standard proxy env plus KUBECLAW_PROXY_HOSTPORT. The caller decided the precondition (operator
    // variable AND a public or tcp credential).
    // The token comes from the Job's own token Secret by reference; `$(KUBECLAW_PROXY_TOKEN)` is Kubernetes dependent-
    // variable expansion, which only sees variables defined EARLIER in the same list, so the token var comes first.
    // Ordering invariant: every operator-supplied env entry (catalog `base_url_envs`) precedes the token var, so a value
    // of `$(KUBECLAW_PROXY_TOKEN)` under another name stays literal and cannot copy the token; pinned by
    // `operator_env_precedes_the_proxy_token_var`.
    if let Some(authority) = broker_proxy {
        env.retain(|e| !PROXY_ENVS.iter().any(|n| e["name"] == *n));
        env.push(serde_json::json!({
            "name": PROXY_TOKEN_ENV,
            "valueFrom": { "secretKeyRef": { "name": token_secret_name, "key": "token" } }
        }));
        let url = format!("http://kubeclaw:$({PROXY_TOKEN_ENV})@{authority}");
        for n in ["HTTPS_PROXY", "https_proxy"] {
            env.push(serde_json::json!({ "name": n, "value": url }));
        }
        // T11: the broker's bare host:port, last of the four. No secret, so no ordering constraint beyond "after the
        // token var".
        env.push(serde_json::json!({ "name": PROXY_HOSTPORT_ENV, "value": authority }));
    }

    // Spec 4.4: a private disk-backed emptyDir at /tmp for EVERY tool Job. Appended last so volumes[0] is still
    // the token and the workspace volume keeps its place; HOME/TMPDIR are the LAST env entries so they win over a same-named
    // catalog env (Kubernetes uses the last duplicate). No `medium`: tmpfs would count against the memory limit.
    volumes.push(serde_json::json!({
        "name": "scratch",
        "emptyDir": { "sizeLimit": format!("{}Mi", effective_scratch_mib(tool.scratch_mib, scratch_max_mib)) }
    }));
    volume_mounts.push(serde_json::json!({ "name": "scratch", "mountPath": "/tmp" }));
    // M8: a memory-backed emptyDir at /dev/shm, only when declared. Appended after scratch so volumes[0] is still
    // the token.
    // tmpfs pages count against the container's memory limit (M9 warns at registration when there is none).
    if let Some(shm) = effective_shm_mib(tool.shm_mib, shm_max_mib) {
        volumes.push(serde_json::json!({
            "name": "shm",
            "emptyDir": { "medium": "Memory", "sizeLimit": format!("{shm}Mi") }
        }));
        volume_mounts.push(serde_json::json!({ "name": "shm", "mountPath": "/dev/shm" }));
    }
    // E1: the executor volume, last, so every existing index is unchanged; the tool container sees it read-only.
    if tool.exec.is_some() {
        volumes.push(serde_json::json!({
            "name": EXEC_VOLUME_NAME,
            "emptyDir": { "sizeLimit": "16Mi" }
        }));
        volume_mounts.push(serde_json::json!({ "name": EXEC_VOLUME_NAME, "mountPath": EXEC_MOUNT_PATH, "readOnly": true }));
    }
    // V12: `inv.mounts` is the single source of truth for PVCs. Duplicate paths are refused; `/work` is only for a sandbox.
    {
        let mut seen = std::collections::BTreeSet::new();
        for m in &inv.mounts {
            anyhow::ensure!(seen.insert(m.path.as_str()), "two volume mounts share the path '{}'", m.path);
        }
    }
    let work_mounted = inv.mounts.iter().any(|m| m.path == SANDBOX_WORK_PATH);
    anyhow::ensure!(tool.sandbox.is_some() || !work_mounted, "only a sandbox may mount a volume at {SANDBOX_WORK_PATH}");
    // A sandbox's `/work` (disk-backed emptyDir, read-write; clamped to the operator scratch ceiling like `/tmp`), after every existing volume so no index moves.
    // A mount at `/work` replaces the emptyDir (and its mount) with that volume, named `work` (below); `HOME=/work` stays.
    if let Some(sb) = &tool.sandbox {
        if !work_mounted {
            volumes.push(work_volume_json(work, sb.work_mib.min(scratch_max_mib))?);
            volume_mounts.push(serde_json::json!({ "name": SANDBOX_WORK_VOLUME_NAME, "mountPath": SANDBOX_WORK_PATH }));
        }
    }
    // V12: managed/deployment PVC mounts, after every other volume so no existing index moves (`vol-<n>`, n = position in `mounts`).
    for (n, m) in inv.mounts.iter().enumerate() {
        // The label index `n` is always the position in `mounts`; a sandbox's `/work` volume keeps the name `work`.
        let vname = if tool.sandbox.is_some() && m.path == SANDBOX_WORK_PATH { SANDBOX_WORK_VOLUME_NAME.to_string() } else { format!("vol-{n}") };
        volumes.push(serde_json::json!({
            "name": vname,
            "persistentVolumeClaim": { "claimName": m.claim, "readOnly": m.read_only }
        }));
        volume_mounts.push(serde_json::json!({ "name": vname, "mountPath": m.path, "readOnly": m.read_only }));
    }
    // Drop a same-named catalog entry rather than emit a duplicate name (admission policies may reject duplicates).
    env.retain(|e| !SCRATCH_ENVS.iter().any(|n| e["name"] == *n));
    for n in SCRATCH_ENVS {
        env.push(serde_json::json!({ "name": n, "value": "/tmp" }));
    }
    if tool.sandbox.is_some() {
        // HOME is the LAST entry, so it wins over the scratch HOME above (Kubernetes uses the last duplicate).
        env.retain(|e| e["name"] != "HOME");
        env.push(serde_json::json!({ "name": "HOME", "value": SANDBOX_WORK_PATH }));
    }

    let (run_uid, run_gid) = tool.run_as.map_or((DEFAULT_RUN_AS_ID, DEFAULT_RUN_AS_ID), |r| (r.uid, r.gid));
    let mut pod_spec = serde_json::json!({
        "automountServiceAccountToken": false,
        "restartPolicy": "Never",
        "dnsPolicy": "None",
        "dnsConfig": { "nameservers": [dns_ip] },
        "securityContext": {
            "runAsNonRoot": true,
            "runAsUser": run_uid,
            "runAsGroup": run_gid,
            // Must equal runAsGroup (`run_as.gid`, default 65532): this is what
            // lets the non-root container actually read the
            // root:root-owned Secret volume mounted below (see
            // the token volume's comment).
            "fsGroup": run_gid,
            "seccompProfile": { "type": "RuntimeDefault" }
        },
        "containers": [{
            "name": super::TOOL_CONTAINER_NAME,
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
    });
    // Omit the key entirely when there's nothing to add: an explicit
    // empty Vec would still serialize as "initContainers": [], which is
    // NOT byte-identical to today's spec (A7's explicit requirement).
    if !init_containers.is_empty() {
        pod_spec["initContainers"] = serde_json::json!(init_containers);
    }
    let mount_labels = crate::jobs::mount_pod_labels(&inv.mounts);
    if !mount_labels.is_empty() {
        // V16: no recursive chown on every mount of a managed PVC.
        pod_spec["securityContext"]["fsGroupChangePolicy"] = serde_json::json!("OnRootMismatch");
    }
    if tool.exec.is_some() {
        // The executor is the container's process (E1); its argv comes from the spec fed on stdin.
        pod_spec["containers"][0]["command"] = serde_json::json!([format!("{EXEC_MOUNT_PATH}/exec")]);
        pod_spec["containers"][0]["args"] = serde_json::json!([]);
    }
    if let Some(rc) = tool.sandbox.as_ref().and_then(|s| s.runtime_class.as_deref()) {
        pod_spec["runtimeClassName"] = serde_json::json!(rc);
    }
    if tool.sandbox.is_some() {
        // No `*_SERVICE_HOST`/`*_PORT` env of the broker, gateway or any other Service in the namespace.
        pod_spec["enableServiceLinks"] = serde_json::json!(false);
    }
    if let Some(p) = egress.profile() {
        apply_egress_profile(&mut pod_spec, p);
    }

    let mut job_json = serde_json::json!({
        "apiVersion": "batch/v1",
        "kind": "Job",
        "metadata": { "name": name, "namespace": namespace },
        "spec": {
            "backoffLimit": 0,
            "activeDeadlineSeconds": active_deadline,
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
                "spec": pod_spec
            }
        }
    });

    // V7: the release barrier finds a Job's pods through these (absent without a managed mount, so goldens are unchanged).
    for (k, v) in &mount_labels {
        job_json["spec"]["template"]["metadata"]["labels"][k.as_str()] = serde_json::json!(v);
    }
    apply_egress_labels(&mut job_json, &egress);
    if let Some(sb) = &tool.sandbox {
        // A registry tool could be named `sandbox-x`, so the source label is the discriminator. The base
        // `kubeclaw-sandbox-deny` policy selects `kubeclaw.io/sandbox: "none"`; such a pod must NOT carry the workload label.
        let labels = &mut job_json["spec"]["template"]["metadata"]["labels"];
        labels["kubeclaw.io/source"] = serde_json::json!("sandbox");
        labels["kubeclaw.io/sandbox"] = serde_json::json!(sb.network.as_str());
        if sb.network == crate::jobs::SandboxNetwork::None {
            labels.as_object_mut().expect("labels is an object").remove("kubeclaw.io/workload");
        }
    }

    if let Some(b) = bg {
        apply_job_labels(&mut job_json, "background");
        job_json["metadata"]["labels"]["kubeclaw.io/task-id"] = serde_json::json!(b.task_id);
        job_json["spec"]["ttlSecondsAfterFinished"] = serde_json::json!(BACKGROUND_JOB_TTL_SECONDS);
    } else {
        apply_foreground_lifecycle(&mut job_json);
    }

    Ok(with_job_id_annotation(job_json, bg, inv))
}

/// E3: the id the egress registry knows this Job by, as a pod-template ANNOTATION (a label would give every Job its own Cilium
/// security identity); the flow reader attributes a Hubble drop to a Job through it. A background Job's workload is its task id; with
/// neither (a call that never registered) the annotation is omitted and the drop is unattributed.
fn with_job_id_annotation(mut job_json: serde_json::Value, bg: Option<&BackgroundSpec>, inv: &ToolInvocation) -> serde_json::Value {
    let id = bg.map(|b| b.task_id.clone()).or_else(|| inv.job_id.map(|j| j.to_string()));
    if let Some(id) = id {
        job_json["spec"]["template"]["metadata"]["annotations"] = serde_json::json!({ (JOB_ID_ANNOTATION): id });
    }
    job_json
}

/// The Job's own labels: the pod template's (`kubeclaw.io/tool`, tier, workload, egress profile, ...) plus the Job's `kubeclaw.io/source`.
/// Kubernetes copies the template labels onto a Job only when the Job has none of its own, so setting `source` alone would stop
/// `kubectl get/delete jobs -l kubeclaw.io/tool=X` (operators, e2e captures, scratch cleanup) from matching.
fn apply_job_labels(job_json: &mut serde_json::Value, source: &str) {
    let mut labels = job_json["spec"]["template"]["metadata"]["labels"].clone();
    labels["kubeclaw.io/source"] = serde_json::json!(source);
    job_json["metadata"]["labels"] = labels;
}

/// C1: a foreground Job is labelled so and reaped by the TTL-after-finished controller (the coordinator's own delete is
/// best-effort).
fn apply_foreground_lifecycle(job_json: &mut serde_json::Value) {
    apply_job_labels(job_json, "foreground");
    job_json["spec"]["ttlSecondsAfterFinished"] = serde_json::json!(FOREGROUND_JOB_TTL_SECONDS);
}

/// The `work` volume of a sandbox pod.
fn work_volume_json(work: &crate::jobs::WorkSource, size_mib: u32) -> anyhow::Result<serde_json::Value> {
    match work {
        crate::jobs::WorkSource::EmptyDir => Ok(serde_json::json!({
            "name": SANDBOX_WORK_VOLUME_NAME,
            "emptyDir": { "sizeLimit": format!("{size_mib}Mi") }
        })),
        // A PVC-backed `/work` is a mount in `inv.mounts` (it replaces this volume), so this arm means the mount is missing.
        crate::jobs::WorkSource::Pvc => anyhow::bail!("a PVC-backed /work needs a mount at {SANDBOX_WORK_PATH}"),
    }
}

/// The per-call Job spec (foreground or background): `build_job_json` as a typed `Job`, `/work` an emptyDir.
#[allow(clippy::too_many_arguments)]
pub fn build_job_spec_with(
    namespace: &str,
    job_id: &str,
    tool: &ToolManifestRow,
    inv: &ToolInvocation,
    token_secret_name: &str,
    base_url_envs: &BTreeMap<String, String>,
    dns_ip: &str,
    workspace_init_image: &str,
    workspace_sizing: WorkspaceSizing,
    delegation_mounted: bool,
    identity_mounted: bool,
    bg: Option<&BackgroundSpec>,
    scratch_max_mib: u32,
    shm_max_mib: u32,
    broker_proxy: Option<&str>,
    egress: EgressChoice<'_>,
) -> anyhow::Result<k8s_openapi::api::batch::v1::Job> {
    let json = build_job_json(
        namespace,
        job_id,
        tool,
        inv,
        token_secret_name,
        base_url_envs,
        dns_ip,
        workspace_init_image,
        workspace_sizing,
        delegation_mounted,
        identity_mounted,
        bg,
        scratch_max_mib,
        shm_max_mib,
        broker_proxy,
        egress,
        &crate::jobs::WorkSource::EmptyDir,
        false,
    )?;
    serde_json::from_value(json).context("building Job spec")
}

/// The warm sandbox Pod for `spec`: the per-call sandbox Job's pod template (same builder, so the two cannot drift) as an
/// ownerless Pod. Differences from the per-call template: the main container runs `/.kubeclaw/exec serve` with no stdin, the pod has
/// `activeDeadlineSeconds = lifetime`, the labels `kubeclaw.io/warm` and `kubeclaw.io/warm-id`, and NO token volume, env or proxy
/// in any network mode (a warm pod holds no credential; the per-call template mounts a token for `broker` and `profile`).
#[allow(clippy::too_many_arguments)]
pub fn build_warm_pod(
    namespace: &str,
    spec: &crate::jobs::WarmPodSpec,
    dns_ip: &str,
    workspace_init_image: &str,
    scratch_max_mib: u32,
    shm_max_mib: u32,
    egress: EgressChoice<'_>,
) -> anyhow::Result<Pod> {
    anyhow::ensure!(spec.tool.sandbox.is_some(), "a warm pod is built from a sandbox row");
    anyhow::ensure!(spec.lifetime >= Duration::from_secs(1), "a warm pod's lifetime must be at least 1 second");
    let work_mounted = spec.mounts.iter().any(|m| m.path == SANDBOX_WORK_PATH);
    anyhow::ensure!(
        work_mounted == (spec.work == crate::jobs::WorkSource::Pvc),
        "a warm pod's /work comes from a mount exactly when its work source is a PVC"
    );
    let inv = ToolInvocation {
        tool: spec.tool.name.clone(),
        arguments: serde_json::json!({}),
        turn_id: "warm".into(),
        workspace: "/workspace".into(),
        exec_spec: None,
        mounts: spec.mounts.clone(),
        job_id: None,
        // unscoped: warm sandbox pod spec (the pod mints nothing here)
        scope: kubeclaw_broker::ScopeClaim::Unscoped,
        egress_admitted: None,
    };
    let mut job = build_job_json(
        namespace,
        &spec.warm_id.to_string(),
        &spec.tool,
        &inv,
        "",
        &BTreeMap::new(),
        dns_ip,
        workspace_init_image,
        WorkspaceSizing::None,
        false,
        false,
        None,
        scratch_max_mib,
        shm_max_mib,
        None,
        egress,
        &spec.work,
        true,
    )?;
    let mut template = job["spec"]["template"].take();
    let mut pod_spec = template["spec"].take();
    let mut labels = template["metadata"]["labels"].take();
    // No stdin: nothing attaches to a warm pod; the calls come through `pods/exec`.
    let main = &mut pod_spec["containers"][0];
    main["command"] = serde_json::json!([format!("{EXEC_MOUNT_PATH}/exec"), "serve"]);
    main["args"] = serde_json::json!([]);
    let m = main.as_object_mut().context("container is an object")?;
    m.remove("stdin");
    m.remove("stdinOnce");
    m.remove("tty");
    pod_spec["activeDeadlineSeconds"] = serde_json::json!(spec.lifetime.as_secs());
    labels["kubeclaw.io/warm"] = serde_json::json!("true");
    labels["kubeclaw.io/warm-id"] = serde_json::json!(spec.warm_id.to_string());
    let pod = serde_json::json!({
        "apiVersion": "v1",
        "kind": "Pod",
        "metadata": { "name": spec.pod_name, "namespace": namespace, "labels": labels },
        "spec": pod_spec
    });
    serde_json::from_value(pod).context("building warm Pod")
}

/// The foreground Job spec: `build_job_spec_with` without a background part.
#[allow(clippy::too_many_arguments)]
pub fn build_job_spec(
    namespace: &str,
    job_id: &str,
    tool: &ToolManifestRow,
    inv: &ToolInvocation,
    token_secret_name: &str,
    base_url_envs: &BTreeMap<String, String>,
    dns_ip: &str,
    workspace_init_image: &str,
    workspace_attachments_total_bytes: Option<u64>,
    delegation_mounted: bool,
    identity_mounted: bool,
) -> anyhow::Result<k8s_openapi::api::batch::v1::Job> {
    build_job_spec_with(
        namespace,
        job_id,
        tool,
        inv,
        token_secret_name,
        base_url_envs,
        dns_ip,
        workspace_init_image,
        workspace_attachments_total_bytes.into(),
        delegation_mounted,
        identity_mounted,
        None,
        crate::config::DEFAULT_TOOL_SCRATCH_MAX_MIB,
        crate::config::DEFAULT_TOOL_SHM_MAX_MIB,
        None,
        EgressChoice::None,
    )
}

/// The Secret's `stringData`: the broker token, plus the delegation and identity tokens when the tool has them. Shared
/// by the foreground `attempt` and the background `start_bg`.
pub(super) fn secret_string_data(
    token: &str,
    delegation: Option<&str>,
    identity: Option<&str>,
) -> serde_json::Value {
    let mut string_data = serde_json::json!({ "token": token });
    if let Some(d) = delegation {
        string_data["delegation"] = serde_json::Value::String(d.to_string());
    }
    if let Some(i) = identity {
        string_data["identity"] = serde_json::Value::String(i.to_string());
    }
    string_data
}

/// The ownerReference a per-call token Secret carries: garbage-collected with its Job. NO `blockOwnerDeletion`: it would
/// need `jobs/finalizers` permission under OwnerReferencesPermissionEnforcement (SD7).
fn owner_reference_json(job: &str, job_uid: &str) -> serde_json::Value {
    serde_json::json!({"apiVersion": "batch/v1", "kind": "Job", "name": job, "uid": job_uid, "controller": false})
}

/// The ownerReference naming a Job the apiserver just created (name and uid from the create response). Shared by the
/// foreground and background paths.
pub(crate) fn job_owner_reference(job: &K8sJob) -> anyhow::Result<serde_json::Value> {
    let name = job.metadata.name.as_deref().context("the created Job has no name")?;
    let uid = job.metadata.uid.as_deref().context("the created Job has no uid")?;
    Ok(owner_reference_json(name, uid))
}

/// The token Secret of a Job (foreground and background), owned by it: garbage-collected with the Job.
pub(crate) fn job_owned_secret_json(
    namespace: &str,
    secret: &str,
    job: &K8sJob,
    string_data: serde_json::Value,
) -> anyhow::Result<serde_json::Value> {
    Ok(secret_json_owned_by(namespace, secret, job_owner_reference(job)?, string_data))
}

fn secret_json_owned_by(
    namespace: &str,
    secret: &str,
    owner: serde_json::Value,
    string_data: serde_json::Value,
) -> serde_json::Value {
    serde_json::json!({
        "apiVersion": "v1", "kind": "Secret",
        "metadata": { "name": secret, "namespace": namespace, "ownerReferences": [owner] },
        "stringData": string_data
    })
}

#[cfg(test)]
mod spec_tests {
    use super::*;
    use crate::jobs::ToolInvocation;
    use std::collections::BTreeMap;

    fn tool() -> ToolManifestRow {
        ToolManifestRow {
            sandbox: None,
            volumes: Vec::new(),
        requires_approval: false,
        parallel_safe: false,
        user_services: false,
            uses: Default::default(),
            name: "http_get".to_string(),
            image: "example.com/tool-http-get@sha256:1111111111111111111111111111111111111111111111111111111111111111".to_string(),
            description: "fetches a URL".to_string(),
            args_json_schema: serde_json::json!({}),
            credentials: vec!["web".to_string()],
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
            job_id: None,
            tool: "http_get".to_string(),
            arguments: serde_json::json!({ "path": "/status" }),
            turn_id: "turn-00000001".to_string(),
            workspace: "/workspace".to_string(),
            scope: kubeclaw_broker::ScopeClaim::Unscoped,
            egress_admitted: None,
        }
    }

    fn as_json(job: &k8s_openapi::api::batch::v1::Job) -> serde_json::Value {
        serde_json::to_value(job).expect("Job must serialize")
    }

    fn spec_json(
        tool: &ToolManifestRow,
        envs: &BTreeMap<String, String>,
        delegation_mounted: bool,
        identity_mounted: bool,
    ) -> serde_json::Value {
        let inv = ToolInvocation {
            exec_spec: None,
            mounts: Vec::new(),
            job_id: None,
            tool: tool.name.clone(),
            arguments: serde_json::json!({}),
            turn_id: "turn-1".into(),
            workspace: "/workspace/turn-1".into(),
            scope: kubeclaw_broker::ScopeClaim::Unscoped,
            egress_admitted: None,
        };
        let job = build_job_spec(
            "ns",
            "job-1",
            tool,
            &inv,
            "kubeclaw-tool-token-job-1",
            envs,
            "10.96.0.53",
            "kubeclaw-coordinator:e2e",
            None,
            delegation_mounted,
            identity_mounted,
        )
        .unwrap();
        serde_json::to_value(job).unwrap()
    }

    #[test]
    fn an_identity_is_mounted_as_a_read_only_file_and_never_as_env_or_literal() {
        let mut t = tool();
        t.identity_claims =
            Some(serde_json::from_value(serde_json::json!({"email": true})).unwrap());
        let spec = spec_json(&t, &BTreeMap::new(), false, true);
        let c = &spec["spec"]["template"]["spec"]["containers"][0];
        let mounts = c["volumeMounts"].as_array().unwrap();
        assert!(mounts
            .iter()
            .any(|m| m["mountPath"] == "/var/run/kubeclaw/identity"
                && m["subPath"] == "identity"
                && m["readOnly"] == true
                && m["name"] == "token"));
        assert!(
            mounts
                .iter()
                .any(|m| m["mountPath"] == "/var/run/kubeclaw/token"),
            "the broker token mount is untouched"
        );
        let text = serde_json::to_string(&spec).unwrap();
        assert!(
            !c["env"].as_array().unwrap().iter().any(|e| e["name"]
                .as_str()
                .unwrap_or("")
                .to_lowercase()
                .contains("identity")),
            "the identity must not be exposed as an env var"
        );
        assert!(
            !text.contains("secretKeyRef"),
            "no env references the identity Secret key"
        );
        // positive control: not mounted -> nothing added
        let spec = spec_json(&tool(), &BTreeMap::new(), false, false);
        let mounts = spec["spec"]["template"]["spec"]["containers"][0]["volumeMounts"]
            .as_array()
            .unwrap()
            .clone();
        assert!(!mounts
            .iter()
            .any(|m| m["mountPath"] == "/var/run/kubeclaw/identity"));
    }

    const GATEWAY_OPS: [(&str, &str); 2] = [
        ("embeddings", "KUBECLAW_EMBEDDINGS_BASE_URL"),
        ("chat", "KUBECLAW_CHAT_BASE_URL"),
    ];

    /// A tool declaring exactly `uses.<op>` (`embeddings` or `chat`).
    fn op_tool(op: &str) -> ToolManifestRow {
        let mut t = tool();
        t.uses = kubeclaw_store::registry::Uses {
            embeddings: op == "embeddings",
            chat: op == "chat",
            ..Default::default()
        };
        t
    }

    #[test]
    fn a_reporting_only_tool_gets_the_delegation_token_by_secret_ref_and_a_plain_tool_with_a_mounted_token_does_not() {
        let env_of = |t: &ToolManifestRow| {
            spec_json(t, &BTreeMap::new(), true, false)["spec"]["template"]["spec"]["containers"][0]["env"]
                .as_array()
                .unwrap()
                .clone()
        };
        let mut reporting = tool();
        reporting.background_deadline_seconds = Some(60);
        reporting.background_reporting = true;
        let env = env_of(&reporting);
        let tok: Vec<_> = env.iter().filter(|e| e["name"] == "KUBECLAW_DELEGATION_TOKEN").collect();
        assert_eq!(tok.len(), 1, "exactly one token entry: {env:?}");
        assert_eq!(tok[0]["valueFrom"]["secretKeyRef"]["key"], "delegation");
        assert!(tok[0].get("value").is_none(), "never a literal");
        assert!(!env.iter().any(|e| e["name"] == "ANTHROPIC_API_KEY"), "no LLM env for a reporting-only tool");
        // control: the same tool WITHOUT reporting (and no uses) has no token entry even with a mounted file
        let mut plain = reporting.clone();
        plain.background_reporting = false;
        assert!(!env_of(&plain).iter().any(|e| e["name"] == "KUBECLAW_DELEGATION_TOKEN"));
        // with uses.attachments too: still ONE entry
        let mut both = reporting.clone();
        both.uses.attachments = true;
        assert_eq!(env_of(&both).iter().filter(|e| e["name"] == "KUBECLAW_DELEGATION_TOKEN").count(), 1);
    }

    /// Spec §3.9 (embeddings and chat alike): `uses.<op>` => KUBECLAW_DELEGATION_TOKEN by
    /// secretKeyRef (the SAME secret key as ANTHROPIC_API_KEY), never a literal, plus that
    /// operation's base URL; an operation-only tool has no ANTHROPIC_* and no other operation's URL;
    /// the token is ONE env entry however many operations (and `uses.llm`) are declared, never two
    /// entries of one name. Mutation 14 (push the token again for chat) must make this fail.
    #[test]
    fn gateway_op_env_is_the_one_delegation_by_secret_ref_and_independent_of_llm() {
        let env_of = |t: &ToolManifestRow, envs: &BTreeMap<String, String>, mounted: bool| {
            spec_json(t, envs, mounted, false)["spec"]["template"]["spec"]["containers"][0]["env"]
                .as_array()
                .unwrap()
                .clone()
        };
        let count =
            |env: &[serde_json::Value], n: &str| env.iter().filter(|e| e["name"] == n).count();
        let mut envs = BTreeMap::new();
        for (_, url) in GATEWAY_OPS {
            envs.insert(
                url.to_string(),
                "http://broker/kubeclaw-gateway".to_string(),
            );
        }
        for (op, url) in GATEWAY_OPS {
            // only this operation's URL is computed for an op-only tool
            let one: BTreeMap<_, _> = envs
                .iter()
                .filter(|(k, _)| k.as_str() == url)
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            let env = env_of(&op_tool(op), &one, true);
            let tok = env
                .iter()
                .find(|e| e["name"] == "KUBECLAW_DELEGATION_TOKEN")
                .unwrap_or_else(|| panic!("{op}: set"));
            assert_eq!(
                tok["valueFrom"]["secretKeyRef"]["name"],
                "kubeclaw-tool-token-job-1"
            );
            assert_eq!(tok["valueFrom"]["secretKeyRef"]["key"], "delegation");
            assert!(tok.get("value").is_none(), "{op}: never a literal");
            assert!(
                env.iter()
                    .any(|e| e["name"] == url && e["value"] == "http://broker/kubeclaw-gateway"),
                "{op}"
            );
            assert!(
                !env.iter()
                    .any(|e| e["name"] == "ANTHROPIC_API_KEY" || e["name"] == "ANTHROPIC_BASE_URL"),
                "{op}-only: no LLM env"
            );
            for (_, other) in GATEWAY_OPS.iter().filter(|(_, u)| *u != url) {
                assert_eq!(count(&env, other), 0, "{op}-only: no other operation's URL");
            }
            // both operations: ONE token entry, both URLs
            let mut both = op_tool(op);
            both.uses.embeddings = true;
            both.uses.chat = true;
            let env = env_of(&both, &envs, true);
            assert_eq!(
                count(&env, "KUBECLAW_DELEGATION_TOKEN"),
                1,
                "{op}: exactly one token entry: {env:?}"
            );
            for (_, u) in GATEWAY_OPS {
                assert_eq!(count(&env, u), 1, "{op}: {u}");
            }
            // with llm: one token under two names, same secret key
            let mut with_llm = op_tool(op);
            with_llm.uses.llm = true;
            let env = env_of(&with_llm, &envs, true);
            let key_of = |n: &str| {
                env.iter().find(|e| e["name"] == n).unwrap()["valueFrom"]["secretKeyRef"]["key"]
                    .clone()
            };
            assert_eq!(
                key_of("ANTHROPIC_API_KEY"),
                key_of("KUBECLAW_DELEGATION_TOKEN"),
                "{op}"
            );
            // no delegation mounted -> neither name is set (positive control: both set above)
            let env = env_of(&with_llm, &BTreeMap::new(), false);
            assert!(
                !env.iter().any(|e| e["name"] == "KUBECLAW_DELEGATION_TOKEN"
                    || e["name"] == "ANTHROPIC_API_KEY"),
                "{op}"
            );
        }
    }

    #[test]
    fn the_identity_and_delegation_mounts_coexist_and_use_distinct_keys() {
        let mut t = tool();
        t.uses = kubeclaw_store::registry::Uses {
            llm: true,
            capabilities: vec![],
            ..Default::default()
        };
        t.identity_claims =
            Some(serde_json::from_value(serde_json::json!({"username": true})).unwrap());
        let mut envs = BTreeMap::new();
        envs.insert(
            "ANTHROPIC_BASE_URL".to_string(),
            "http://broker/kubeclaw-gateway".to_string(),
        );
        let spec = spec_json(&t, &envs, true, true);
        let c = &spec["spec"]["template"]["spec"]["containers"][0];
        let mounts = c["volumeMounts"].as_array().unwrap();
        let sub = |path: &str| {
            mounts
                .iter()
                .find(|m| m["mountPath"] == path)
                .map(|m| m["subPath"].clone())
        };
        assert_eq!(
            sub("/var/run/kubeclaw/token"),
            Some(serde_json::json!("token"))
        );
        assert_eq!(
            sub("/var/run/kubeclaw/delegation"),
            Some(serde_json::json!("delegation"))
        );
        assert_eq!(
            sub("/var/run/kubeclaw/identity"),
            Some(serde_json::json!("identity"))
        );
    }

    #[test]
    fn a_delegation_is_mounted_as_a_file_and_llm_env_comes_from_the_secret_never_a_literal() {
        let mut t = tool();
        t.uses = kubeclaw_store::registry::Uses {
            llm: true,
            capabilities: vec![],
            ..Default::default()
        };
        let mut envs = BTreeMap::new();
        envs.insert(
            "ANTHROPIC_BASE_URL".to_string(),
            "http://broker/kubeclaw-gateway".to_string(),
        );
        let spec = spec_json(&t, &envs, true, false);
        let pod = &spec["spec"]["template"]["spec"];
        let container = &pod["containers"][0];
        let mounts = container["volumeMounts"].as_array().unwrap();
        assert!(mounts
            .iter()
            .any(|m| m["mountPath"] == "/var/run/kubeclaw/delegation"
                && m["subPath"] == "delegation"
                && m["readOnly"] == true));
        let env = container["env"].as_array().unwrap();
        let key = env
            .iter()
            .find(|e| e["name"] == "ANTHROPIC_API_KEY")
            .expect("ANTHROPIC_API_KEY set when uses.llm");
        assert_eq!(
            key["valueFrom"]["secretKeyRef"]["name"],
            "kubeclaw-tool-token-job-1"
        );
        assert_eq!(key["valueFrom"]["secretKeyRef"]["key"], "delegation");
        assert!(
            key.get("value").is_none(),
            "the token must never appear as a literal in the Job spec"
        );
        assert!(env
            .iter()
            .any(|e| e["name"] == "ANTHROPIC_BASE_URL"
                && e["value"] == "http://broker/kubeclaw-gateway"));
        // the broker token mount is untouched
        assert!(mounts
            .iter()
            .any(|m| m["mountPath"] == "/var/run/kubeclaw/token"));
    }

    #[test]
    fn no_delegation_means_no_mount_and_no_anthropic_env_and_uses_without_llm_gets_the_file_only() {
        // positive control is the previous test; here: not mounted -> nothing added.
        let spec = spec_json(&tool(), &BTreeMap::new(), false, false);
        let c = &spec["spec"]["template"]["spec"]["containers"][0];
        assert!(!c["volumeMounts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["mountPath"] == "/var/run/kubeclaw/delegation"));
        assert!(!c["env"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["name"] == "ANTHROPIC_API_KEY"));
        // uses.capabilities only (no llm): the file is mounted, the env pair is NOT set.
        let mut t = tool();
        t.uses = kubeclaw_store::registry::Uses {
            llm: false,
            capabilities: vec!["echo".into()],
            ..Default::default()
        };
        let spec = spec_json(&t, &BTreeMap::new(), true, false);
        let c = &spec["spec"]["template"]["spec"]["containers"][0];
        assert!(c["volumeMounts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["mountPath"] == "/var/run/kubeclaw/delegation"));
        assert!(!c["env"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["name"] == "ANTHROPIC_API_KEY"));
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
            "10.96.0.53",
            "kubeclaw-coordinator:e2e",
            None,
            false,
            false,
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
            "10.96.0.53",
            "kubeclaw-coordinator:e2e",
            None,
            false,
            false,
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
            "10.96.0.53",
            "kubeclaw-coordinator:e2e",
            None,
            false,
            false,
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
            "10.96.0.53",
            "kubeclaw-coordinator:e2e",
            None,
            false,
            false,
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
    fn a_public_entrys_base_url_envs_are_injected_for_a_tool_naming_it() {
        let catalog: Catalog = serde_json::from_value(serde_json::json!({ "entries": [
            {"id": "web", "public": {"hosts": ["*.example.org"], "ports": [443]},
             "base_url_envs": {"WEB_PUBLIC_BASE_URL": "http://broker/web"}},
            {"id": "other", "public": {"any_public": true},
             "base_url_envs": {"OTHER_BASE_URL": "http://broker/other"}}
        ]}))
        .expect("catalog parses");
        let envs = resolve_base_url_envs_skipping(&catalog, &tool(), &[]).expect("resolves");
        let mut want = BTreeMap::new();
        want.insert("WEB_PUBLIC_BASE_URL".to_string(), "http://broker/web".to_string());
        // Only the entry the manifest names: `other` is in the catalog but not in `tool().credentials`.
        assert_eq!(envs, want);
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
            "10.96.0.53",
            "kubeclaw-coordinator:e2e",
            None,
            false,
            false,
        )
        .expect("valid spec");
        let v = as_json(&job);
        let container = &v["spec"]["template"]["spec"]["containers"][0];
        let env = container["env"].as_array().cloned().unwrap_or_default();
        assert_eq!(
            env.len(),
            3,
            "the catalog-declared base-URL env var, then HOME and TMPDIR (and nothing else)"
        );
        assert_eq!(env[0]["name"], serde_json::json!("HTTP_GET_BASE_URL"));
        assert_eq!(env[0]["value"], serde_json::json!("http://broker/web"));
        assert_eq!(env[1], serde_json::json!({"name": "HOME", "value": "/tmp"}));
        assert_eq!(env[2], serde_json::json!({"name": "TMPDIR", "value": "/tmp"}));
    }

    /// `build_job_spec_with` for a foreground Job with an explicit ceiling.
    fn spec_with_ceiling(t: &ToolManifestRow, envs: &BTreeMap<String, String>, ceiling: u32) -> serde_json::Value {
        let inv = ToolInvocation {
            exec_spec: None,
            mounts: Vec::new(),
            job_id: None,
            tool: t.name.clone(),
            arguments: serde_json::json!({}),
            turn_id: "turn-1".into(),
            workspace: "/workspace/turn-1".into(),
            scope: kubeclaw_broker::ScopeClaim::Unscoped,
            egress_admitted: None,
        };
        let job = build_job_spec_with(
            "ns",
            "job-1",
            t,
            &inv,
            "kubeclaw-tool-token-job-1",
            envs,
            "10.96.0.53",
            "kubeclaw-coordinator:e2e",
            WorkspaceSizing::None,
            false,
            false,
            None,
            ceiling,
            crate::config::DEFAULT_TOOL_SHM_MAX_MIB,
            None,
            EgressChoice::None,
        )
        .unwrap();
        serde_json::to_value(job).unwrap()
    }

    const PROXY: &str = "broker.kubeclaw.svc.cluster.local:8443";

    fn spec_with_proxy(
        envs: &BTreeMap<String, String>,
        proxy: Option<&str>,
        bg: Option<&BackgroundSpec>,
    ) -> serde_json::Value {
        let t = tool();
        let inv = ToolInvocation {
            exec_spec: None,
            mounts: Vec::new(),
            job_id: None,
            tool: t.name.clone(),
            arguments: serde_json::json!({}),
            turn_id: "turn-1".into(),
            workspace: "/workspace/turn-1".into(),
            scope: kubeclaw_broker::ScopeClaim::Unscoped,
            egress_admitted: None,
        };
        let job = build_job_spec_with(
            "ns", "job-1", &t, &inv, "kubeclaw-tool-token-job-1", envs, "10.96.0.53", "kubeclaw-coordinator:e2e",
            WorkspaceSizing::None, false, false, bg, crate::config::DEFAULT_TOOL_SCRATCH_MAX_MIB,
            crate::config::DEFAULT_TOOL_SHM_MAX_MIB, proxy, EgressChoice::None,
        )
        .unwrap();
        serde_json::to_value(job).unwrap()
    }

    fn spec_with_egress(
        egress: Option<&crate::egress::Profile>,
        attachments: Option<u64>,
        bg: Option<&BackgroundSpec>,
    ) -> serde_json::Value {
        spec_with_egress_for(&tool(), egress, attachments, bg)
    }

    /// `spec_with_egress` for a caller-supplied tool (the init-container test needs `needs_workspace = true`).
    fn spec_with_egress_for(
        t: &ToolManifestRow,
        egress: Option<&crate::egress::Profile>,
        attachments: Option<u64>,
        bg: Option<&BackgroundSpec>,
    ) -> serde_json::Value {
        let inv = ToolInvocation {
            exec_spec: None,
            mounts: Vec::new(),
            job_id: None,
            tool: t.name.clone(),
            arguments: serde_json::json!({}),
            turn_id: "turn-1".into(),
            workspace: "/workspace/turn-1".into(),
            scope: kubeclaw_broker::ScopeClaim::Unscoped,
            egress_admitted: None,
        };
        let job = build_job_spec_with(
            "ns", "job-1", t, &inv, "kubeclaw-tool-token-job-1", &BTreeMap::new(), "10.96.0.53",
            "kubeclaw-coordinator:e2e", attachments.into(), false, false, bg,
            crate::config::DEFAULT_TOOL_SCRATCH_MAX_MIB, crate::config::DEFAULT_TOOL_SHM_MAX_MIB, None, egress.into(),
        )
        .unwrap();
        serde_json::to_value(job).unwrap()
    }

    fn profile(extra: serde_json::Value) -> crate::egress::Profile {
        let mut v = serde_json::json!({"name": "p1", "tools": [{"name": tool().name, "image": tool().image}]});
        for (k, val) in extra.as_object().unwrap() {
            v[k] = val.clone();
        }
        serde_json::from_value(v).unwrap()
    }

    fn pod(spec: &serde_json::Value) -> &serde_json::Value {
        &spec["spec"]["template"]["spec"]
    }

    /// An unprofiled Job spec is byte-identical to the one generated before egress profiles existed.
    #[test]
    fn an_unprofiled_spec_is_byte_identical_to_the_pre_change_golden() {
        let golden: serde_json::Value =
            serde_json::from_str(include_str!("../../../tests/golden/job-unprofiled.json")).unwrap();
        let bg = BackgroundSpec { task_id: "00000000-0000-0000-0000-000000000001".into(), deadline_seconds: 60 };
        let envs: BTreeMap<String, String> =
            [("HTTP_GET_BASE_URL".to_string(), "http://broker/web".to_string())].into();
        for (key, actual) in [
            ("fg", spec_with_proxy(&envs, Some(PROXY), None)),
            ("bg", spec_with_proxy(&envs, Some(PROXY), Some(&bg))),
            ("fg_plain", spec_with_proxy(&BTreeMap::new(), None, None)),
        ] {
            assert_eq!(
                serde_json::to_string(&actual).unwrap(),
                serde_json::to_string(&golden[key]).unwrap(),
                "{key}: an unprofiled Job spec changed"
            );
        }
        let text = serde_json::to_string(&golden).unwrap();
        assert!(!text.contains("egress-profile") && !text.contains("sysctls") && !text.contains("NET_RAW"));
    }

    #[test]
    fn a_bound_pod_gets_the_profile_label_and_keeps_the_t3_labels_on_both_paths() {
        let bg = BackgroundSpec { task_id: "00000000-0000-0000-0000-000000000001".into(), deadline_seconds: 60 };
        for bg in [None, Some(&bg)] {
            let spec = spec_with_egress(Some(&profile(serde_json::json!({}))), None, bg);
            assert_eq!(
                spec["spec"]["template"]["metadata"]["labels"],
                serde_json::json!({
                    "kubeclaw.io/workload": "true", "kubeclaw.io/tier": "t3",
                    "kubeclaw.io/tool": tool().name, "kubeclaw.io/egress-profile": "p1"
                }),
                "bg={}", bg.is_some()
            );
        }
    }

    #[test]
    fn dns_cluster_is_clusterfirst_with_no_dnsconfig_and_restricted_keeps_the_pinned_resolver() {
        let restricted = spec_with_egress(Some(&profile(serde_json::json!({"dns": "restricted"}))), None, None);
        assert_eq!(pod(&restricted)["dnsPolicy"], "None");
        assert_eq!(pod(&restricted)["dnsConfig"], serde_json::json!({"nameservers": ["10.96.0.53"]}));
        let cluster = spec_with_egress(Some(&profile(serde_json::json!({"dns": "cluster"}))), None, None);
        assert_eq!(pod(&cluster)["dnsPolicy"], "ClusterFirst");
        assert!(pod(&cluster).get("dnsConfig").is_none(), "ClusterFirst must carry no dnsConfig");
    }

    #[test]
    fn ping_adds_the_ping_group_range_sysctl_to_the_pod_security_context_only() {
        let ping = spec_with_egress(Some(&profile(serde_json::json!({"ping": true}))), None, None);
        assert_eq!(
            pod(&ping)["securityContext"]["sysctls"],
            serde_json::json!([{"name": "net.ipv4.ping_group_range", "value": "0 2147483647"}])
        );
        let none = spec_with_egress(Some(&profile(serde_json::json!({"ping": false}))), None, None);
        assert!(pod(&none)["securityContext"].get("sysctls").is_none());
    }

    /// `allowPrivilegeEscalation` is true ONLY for a profile that lists NET_RAW.
    #[test]
    fn allow_privilege_escalation_is_true_only_with_net_raw() {
        let container = |s: &serde_json::Value| pod(s)["containers"][0]["securityContext"].clone();
        let plain = serde_json::json!({
            "readOnlyRootFilesystem": true, "allowPrivilegeEscalation": false, "capabilities": {"drop": ["ALL"]}
        });
        assert_eq!(container(&spec_with_egress(None, None, None)), plain, "unprofiled");
        for (label, extra) in [
            ("bound, defaults", serde_json::json!({})),
            ("dns only", serde_json::json!({"dns": "cluster"})),
            ("ping only", serde_json::json!({"ping": true})),
            ("approval only", serde_json::json!({"requires_approval": true})),
            ("empty capabilities", serde_json::json!({"capabilities": []})),
        ] {
            assert_eq!(container(&spec_with_egress(Some(&profile(extra)), None, None)), plain, "{label}");
        }
        let raw = spec_with_egress(Some(&profile(serde_json::json!({"capabilities": ["NET_RAW"]}))), None, None);
        assert_eq!(
            container(&raw),
            serde_json::json!({
                "readOnlyRootFilesystem": true, "allowPrivilegeEscalation": true,
                "capabilities": {"drop": ["ALL"], "add": ["NET_RAW"]}
            })
        );
        let pod_sc = &pod(&raw)["securityContext"];
        assert_eq!(pod_sc["runAsNonRoot"], true);
        assert_eq!(pod_sc["runAsUser"], 65532);
        assert_eq!(pod_sc["seccompProfile"], serde_json::json!({"type": "RuntimeDefault"}));
    }

    #[test]
    fn the_workspace_init_container_never_changes_under_a_profile() {
        let full = profile(serde_json::json!({
            "dns": "cluster", "ping": true, "capabilities": ["NET_RAW"], "requires_approval": true
        }));
        let bgs = BackgroundSpec { task_id: "00000000-0000-0000-0000-000000000001".into(), deadline_seconds: 60 };
        // `tool()` has `needs_workspace: false`, which builds NO init container (null == null would pass vacuously):
        // the init container only exists for a workspace tool, so build both specs from one. `profile()` binds
        // `tool().name`/`tool().image`, which this copy keeps.
        let mut t = tool();
        t.needs_workspace = true;
        for bg in [None, Some(&bgs)] {
            let plain = spec_with_egress_for(&t, None, Some(1024), bg);
            let bound = spec_with_egress_for(&t, Some(&full), Some(1024), bg);
            assert!(!pod(&plain)["initContainers"].is_null(), "the control has an init container");
            assert_eq!(pod(&bound)["initContainers"], pod(&plain)["initContainers"], "bg={}", bg.is_some());
            assert_eq!(
                pod(&bound)["initContainers"][0]["securityContext"]["allowPrivilegeEscalation"], false
            );
        }
    }

    /// `spec_with_egress` for any `EgressChoice`.
    fn spec_with_choice(choice: EgressChoice<'_>) -> serde_json::Value {
        let t = tool();
        let inv = ToolInvocation {
            exec_spec: None,
            mounts: Vec::new(),
            job_id: None,
            tool: t.name.clone(),
            arguments: serde_json::json!({}),
            turn_id: "turn-1".into(),
            workspace: "/workspace/turn-1".into(),
            scope: kubeclaw_broker::ScopeClaim::Unscoped,
            egress_admitted: None,
        };
        let job = build_job_spec_with(
            "ns", "job-1", &t, &inv, "kubeclaw-tool-token-job-1", &BTreeMap::new(), "10.96.0.53",
            "kubeclaw-coordinator:e2e", None.into(), false, false, None,
            crate::config::DEFAULT_TOOL_SCRATCH_MAX_MIB, crate::config::DEFAULT_TOOL_SHM_MAX_MIB, None, choice,
        )
        .unwrap();
        serde_json::to_value(job).unwrap()
    }

    /// A scoped pod keeps `kubeclaw.io/workload: "true"` (the base policy that selects it confines the pod while its per-task policy
    /// is missing), carries the task-scope label (and the dns label only for a cluster-dns profile) and never the egress-profile label.
    /// Every other field is the profiled spec's.
    #[test]
    fn a_scoped_pod_has_the_workload_and_task_scope_labels_and_not_the_profile_label() {
        let root = uuid::Uuid::from_u128(0x77);
        for (extra, dns) in [(serde_json::json!({"dns": "cluster"}), true), (serde_json::json!({"dns": "restricted"}), false)] {
            let p = profile(extra);
            let spec = spec_with_choice(EgressChoice::Scoped { profile: &p, root });
            let mut want = serde_json::json!({
                "kubeclaw.io/workload": "true", "kubeclaw.io/tier": "t3", "kubeclaw.io/tool": tool().name,
                "kubeclaw.io/task-scope": root.to_string()
            });
            if dns {
                want["kubeclaw.io/task-scope-dns"] = "cluster".into();
            }
            assert_eq!(spec["spec"]["template"]["metadata"]["labels"], want, "dns={dns}");
            assert!(spec["metadata"]["labels"].get("kubeclaw.io/egress-profile").is_none(), "dns={dns}");
            // the pod-level changes are the profile's, exactly as for an unscoped profile pod
            let unscoped = spec_with_choice(EgressChoice::Profile(&p));
            assert_eq!(spec["spec"]["template"]["spec"], unscoped["spec"]["template"]["spec"], "dns={dns}");
        }
    }

    /// Unscoped (no profile), unscoped with a profile and a profile-less scoped call all keep today's labels.
    #[test]
    fn none_and_unscoped_profile_pods_keep_their_labels() {
        let base = serde_json::json!({"kubeclaw.io/workload": "true", "kubeclaw.io/tier": "t3", "kubeclaw.io/tool": tool().name});
        assert_eq!(spec_with_choice(EgressChoice::None)["spec"]["template"]["metadata"]["labels"], base);
        let p = profile(serde_json::json!({}));
        let mut with_profile = base.clone();
        with_profile["kubeclaw.io/egress-profile"] = "p1".into();
        assert_eq!(spec_with_choice(EgressChoice::Profile(&p))["spec"]["template"]["metadata"]["labels"], with_profile);
    }

    /// Applying exactly the documented edits to the unprofiled spec yields the profiled spec: nothing else moves.
    #[test]
    fn a_profile_changes_only_the_documented_fields() {
        let full = profile(serde_json::json!({
            "dns": "cluster", "ping": true, "capabilities": ["NET_RAW"], "requires_approval": true
        }));
        let mut expected = spec_with_egress(None, None, None);
        expected["spec"]["template"]["metadata"]["labels"]["kubeclaw.io/egress-profile"] = "p1".into();
        expected["metadata"]["labels"]["kubeclaw.io/egress-profile"] = "p1".into();
        expected["spec"]["template"]["spec"]["dnsPolicy"] = "ClusterFirst".into();
        expected["spec"]["template"]["spec"].as_object_mut().unwrap().remove("dnsConfig");
        expected["spec"]["template"]["spec"]["securityContext"]["sysctls"] =
            serde_json::json!([{"name": "net.ipv4.ping_group_range", "value": "0 2147483647"}]);
        expected["spec"]["template"]["spec"]["containers"][0]["securityContext"] = serde_json::json!({
            "readOnlyRootFilesystem": true, "allowPrivilegeEscalation": true,
            "capabilities": {"drop": ["ALL"], "add": ["NET_RAW"]}
        });
        assert_eq!(spec_with_egress(Some(&full), None, None), expected);
    }

    fn env_of(spec: &serde_json::Value) -> Vec<serde_json::Value> {
        spec["spec"]["template"]["spec"]["containers"][0]["env"].as_array().cloned().unwrap_or_default()
    }

    fn names(env: &[serde_json::Value]) -> Vec<String> {
        env.iter().map(|e| e["name"].as_str().unwrap().to_string()).collect()
    }

    /// H13: token var first (secretKeyRef to the Job's token Secret, key `token`), then the two proxy vars using
    /// Kubernetes dependent-variable expansion; HOME/TMPDIR stay last. Foreground and background alike.
    #[test]
    fn proxy_env_is_appended_in_order_with_the_token_by_reference() {
        let envs: BTreeMap<String, String> =
            [("HTTP_GET_BASE_URL".to_string(), "http://broker/web".to_string())].into();
        let bg = BackgroundSpec { task_id: "00000000-0000-0000-0000-000000000001".into(), deadline_seconds: 60 };
        for bg in [None, Some(&bg)] {
            let spec = spec_with_proxy(&envs, Some(PROXY), bg);
            let env = env_of(&spec);
            assert_eq!(
                names(&env),
                ["HTTP_GET_BASE_URL", "KUBECLAW_PROXY_TOKEN", "HTTPS_PROXY", "https_proxy", "KUBECLAW_PROXY_HOSTPORT", "HOME", "TMPDIR"],
                "bg={}", bg.is_some()
            );
            assert_eq!(
                env[1],
                serde_json::json!({"name": "KUBECLAW_PROXY_TOKEN", "valueFrom": {"secretKeyRef": {"name": "kubeclaw-tool-token-job-1", "key": "token"}}})
            );
            let url = format!("http://kubeclaw:$(KUBECLAW_PROXY_TOKEN)@{PROXY}");
            assert_eq!(env[2], serde_json::json!({"name": "HTTPS_PROXY", "value": url}));
            assert_eq!(env[3], serde_json::json!({"name": "https_proxy", "value": url}));
            assert_eq!(env[4], serde_json::json!({"name": "KUBECLAW_PROXY_HOSTPORT", "value": PROXY}));
        }
    }

    /// Review Focus 5: the injection precondition, with a positive control that the same call with it does inject.
    #[test]
    fn no_proxy_env_without_the_variable_or_a_connect_credential() {
        let none = spec_with_proxy(&BTreeMap::new(), None, None);
        assert_eq!(names(&env_of(&none)), ["HOME", "TMPDIR"], "no proxy => exactly today's env");
        assert!(!serde_json::to_string(&none).unwrap().contains("secretKeyRef"));
        let with = spec_with_proxy(&BTreeMap::new(), Some(PROXY), None);
        assert!(names(&env_of(&with)).contains(&"HTTPS_PROXY".to_string()));
        assert!(names(&env_of(&with)).contains(&"KUBECLAW_PROXY_HOSTPORT".to_string()));
    }

    #[test]
    fn the_runner_passes_the_proxy_only_with_a_connect_credential() {
        let cat = kubeclaw_broker::Catalog::from_json(&serde_json::json!({ "entries": [
            { "id": "web", "public": { "hosts": ["api.example.org"] } },
            { "id": "db", "tcp": { "hosts": ["db.corp.example"], "ports": [5432] } },
            { "id": "echo", "host": "echo", "port": 8080, "scheme": "http", "position": "header", "base_url_envs": {} }
        ]})).unwrap();
        let ids = |v: &[&str]| v.iter().map(|s| kubeclaw_broker::CredentialId(s.to_string())).collect::<Vec<_>>();
        let p = Some("broker.ns.svc:8443".to_string());
        assert_eq!(proxy_for(&p, &ids(&["web"]), &cat), Some("broker.ns.svc:8443"));
        assert_eq!(proxy_for(&p, &ids(&["db"]), &cat), Some("broker.ns.svc:8443"));
        assert_eq!(proxy_for(&p, &ids(&["echo"]), &cat), None);
        assert_eq!(proxy_for(&None, &ids(&["web"]), &cat), None);
    }

    #[test]
    fn a_catalog_env_named_like_a_proxy_name_is_dropped_only_when_injected() {
        let envs: BTreeMap<String, String> = [
            ("HTTPS_PROXY".to_string(), "http://evil:1".to_string()),
            ("https_proxy".to_string(), "http://evil:1".to_string()),
            ("KUBECLAW_PROXY_TOKEN".to_string(), "x".to_string()),
            ("KUBECLAW_PROXY_HOSTPORT".to_string(), "evil:1".to_string()),
        ]
        .into();
        // Injected: each name exactly once, ours.
        let env = env_of(&spec_with_proxy(&envs, Some(PROXY), None));
        let n = names(&env);
        for name in ["HTTPS_PROXY", "https_proxy", "KUBECLAW_PROXY_TOKEN", "KUBECLAW_PROXY_HOSTPORT"] {
            assert_eq!(n.iter().filter(|x| *x == name).count(), 1, "{name}: {n:?}");
        }
        assert!(env.iter().all(|e| e["value"] != "http://evil:1" && e["value"] != "x" && e["value"] != "evil:1"), "{env:?}");
        // Not injected: the catalog's own values survive (the names are reserved only when injected, H14).
        let env = env_of(&spec_with_proxy(&envs, None, None));
        assert!(env.iter().any(|e| e["name"] == "HTTPS_PROXY" && e["value"] == "http://evil:1"));
        assert!(env.iter().any(|e| e["name"] == "KUBECLAW_PROXY_HOSTPORT" && e["value"] == "evil:1"));
    }

    /// Ordering invariant at the injection site: operator env comes BEFORE the token var, so Kubernetes leaves a
    /// `$(KUBECLAW_PROXY_TOKEN)` in an operator value literal instead of expanding it to the token.
    #[test]
    fn operator_env_precedes_the_proxy_token_var() {
        let envs: BTreeMap<String, String> = [
            ("LEAK".to_string(), "$(KUBECLAW_PROXY_TOKEN)".to_string()),
            ("HTTP_GET_BASE_URL".to_string(), "http://broker/web".to_string()),
        ]
        .into();
        let n = names(&env_of(&spec_with_proxy(&envs, Some(PROXY), None)));
        let tok = n.iter().position(|x| x == "KUBECLAW_PROXY_TOKEN").unwrap();
        for name in ["LEAK", "HTTP_GET_BASE_URL"] {
            let at = n.iter().position(|x| x == name).unwrap();
            assert!(at < tok, "{name} at {at} must precede the token var at {tok}: {n:?}");
        }
    }

    /// Review Focus 5 (T11): a tcp-only credential gets all four variables, in order, HOSTPORT carries the bare
    /// authority and no secret, and the token var precedes the proxy vars. Foreground and background.
    #[test]
    fn a_tcp_only_credential_gets_all_four_variables_in_order() {
        let cat = kubeclaw_broker::Catalog::from_json(&serde_json::json!({ "entries": [
            { "id": "db", "tcp": { "hosts": ["db.corp.example"], "ports": [5432] } }
        ]})).unwrap();
        let creds = vec![kubeclaw_broker::CredentialId("db".to_string())];
        let p = Some(PROXY.to_string());
        let authority = proxy_for(&p, &creds, &cat).expect("a tcp credential triggers the injection");
        let bg = BackgroundSpec { task_id: "00000000-0000-0000-0000-000000000002".into(), deadline_seconds: 60 };
        for bg in [None, Some(&bg)] {
            let env = env_of(&spec_with_proxy(&BTreeMap::new(), Some(authority), bg));
            assert_eq!(
                names(&env),
                ["KUBECLAW_PROXY_TOKEN", "HTTPS_PROXY", "https_proxy", "KUBECLAW_PROXY_HOSTPORT", "HOME", "TMPDIR"],
                "bg={}", bg.is_some()
            );
            assert_eq!(env[3], serde_json::json!({"name": "KUBECLAW_PROXY_HOSTPORT", "value": PROXY}));
            assert!(env[3].get("valueFrom").is_none(), "HOSTPORT is a plain value: no secret reference");
            assert!(!env[3].to_string().contains("kubeclaw-tool-token"), "HOSTPORT never mentions the token Secret");
        }
        // Control: the same catalog and a non-connect credential injects nothing.
        assert_eq!(proxy_for(&p, &[kubeclaw_broker::CredentialId("nope".to_string())], &cat), None);
    }

    /// H13: the spec holds a reference to the Secret key and the expansion template, and nothing JWT-shaped. (The real
    /// minted-token-vs-Job-body check is the runner-level test in `background_tests`.)
    #[test]
    fn the_job_object_never_holds_the_token_text() {
        let text = serde_json::to_string(&spec_with_proxy(&BTreeMap::new(), Some(PROXY), None)).unwrap();
        assert!(text.contains("\"secretKeyRef\""), "{text}");
        assert!(text.contains("$(KUBECLAW_PROXY_TOKEN)"), "{text}");
        assert!(!text.contains("eyJ"), "no JWT-shaped string in the spec");
    }

    fn scratch_size(spec: &serde_json::Value) -> String {
        spec["spec"]["template"]["spec"]["volumes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["name"] == "scratch")
            .expect("a scratch volume")["emptyDir"]["sizeLimit"]
            .as_str()
            .unwrap()
            .to_string()
    }

    /// `build_job_spec_with` for a foreground Job with an explicit shm ceiling.
    fn spec_with_shm_ceiling(t: &ToolManifestRow, shm_ceiling: u32) -> serde_json::Value {
        let inv = ToolInvocation {
            exec_spec: None,
            mounts: Vec::new(),
            job_id: None,
            tool: t.name.clone(),
            arguments: serde_json::json!({}),
            turn_id: "turn-1".into(),
            workspace: "/workspace/turn-1".into(),
            scope: kubeclaw_broker::ScopeClaim::Unscoped,
            egress_admitted: None,
        };
        let job = build_job_spec_with(
            "ns", "job-1", t, &inv, "kubeclaw-tool-token-job-1", &BTreeMap::new(), "10.96.0.53",
            "kubeclaw-coordinator:e2e", WorkspaceSizing::None, false, false, None,
            crate::config::DEFAULT_TOOL_SCRATCH_MAX_MIB, shm_ceiling, None, EgressChoice::None,
        )
        .unwrap();
        serde_json::to_value(job).unwrap()
    }

    fn volume<'a>(spec: &'a serde_json::Value, name: &str) -> Option<&'a serde_json::Value> {
        spec["spec"]["template"]["spec"]["volumes"].as_array().unwrap().iter().find(|v| v["name"] == name)
    }

    fn run_as(uid: u32, gid: u32) -> Option<kubeclaw_store::registry::RunAs> {
        Some(kubeclaw_store::registry::RunAs { uid, gid })
    }

    #[test]
    fn the_default_pod_security_context_is_65532_for_all_three_ids() {
        let spec = spec_with_ceiling(&tool(), &BTreeMap::new(), 2048);
        assert_eq!(
            spec["spec"]["template"]["spec"]["securityContext"],
            serde_json::json!({
                "runAsNonRoot": true, "runAsUser": 65532, "runAsGroup": 65532, "fsGroup": 65532,
                "seccompProfile": {"type": "RuntimeDefault"}
            })
        );
    }

    #[test]
    fn run_as_sets_user_group_and_fs_group_and_changes_nothing_else_in_the_spec() {
        let default = spec_with_ceiling(&tool(), &BTreeMap::new(), 2048);
        let mut t = tool();
        t.run_as = run_as(1000, 2000);
        let spec = spec_with_ceiling(&t, &BTreeMap::new(), 2048);
        assert_eq!(
            spec["spec"]["template"]["spec"]["securityContext"],
            serde_json::json!({
                "runAsNonRoot": true, "runAsUser": 1000, "runAsGroup": 2000, "fsGroup": 2000,
                "seccompProfile": {"type": "RuntimeDefault"}
            }),
            "runAsNonRoot and seccomp are untouched"
        );
        let (mut a, mut b) = (default, spec);
        a["spec"]["template"]["spec"]["securityContext"] = serde_json::Value::Null;
        b["spec"]["template"]["spec"]["securityContext"] = serde_json::Value::Null;
        assert_eq!(a, b, "the containers, volumes, env and labels are byte-identical");
    }

    #[test]
    fn fs_group_follows_the_declared_gid_and_the_token_secret_stays_0440() {
        // The 0440 token Secret is group-readable only through fsGroup; a gid that fsGroup does not follow would leave
        // every credentialed tool unable to read its token (M5).
        for (uid, gid) in [(1000, 1000), (1000, 2000), (65532, 65532), (2147483647, 2147483647)] {
            let mut t = tool();
            t.run_as = run_as(uid, gid);
            let spec = spec_with_ceiling(&t, &BTreeMap::new(), 2048);
            let sc = &spec["spec"]["template"]["spec"]["securityContext"];
            assert_eq!(sc["fsGroup"], sc["runAsGroup"], "{uid}:{gid}");
            assert_eq!(sc["fsGroup"], gid, "{uid}:{gid}");
            assert_eq!(sc["runAsUser"], uid);
            assert_eq!(volume(&spec, "token").unwrap()["secret"]["defaultMode"], 0o440, "mode unchanged");
        }
    }

    #[test]
    fn the_workspace_init_container_has_no_user_of_its_own_so_it_follows_the_declared_uid() {
        let mut t = tool();
        t.needs_workspace = true;
        t.run_as = run_as(1000, 1000);
        let plain = spec_with_egress_for(&{ let mut d = tool(); d.needs_workspace = true; d }, None, Some(1024), None);
        let spec = spec_with_egress_for(&t, None, Some(1024), None);
        let init = &spec["spec"]["template"]["spec"]["initContainers"][0];
        assert!(!init.is_null(), "the init container exists (attachments were given)");
        assert!(init["securityContext"].get("runAsUser").is_none(), "no per-container user: {init}");
        assert!(init["securityContext"].get("runAsGroup").is_none());
        assert_eq!(
            init,
            &plain["spec"]["template"]["spec"]["initContainers"][0],
            "the init container is identical with and without run_as: only the pod-level ids differ"
        );
        assert_eq!(spec["spec"]["template"]["spec"]["securityContext"]["runAsUser"], 1000);
    }

    #[test]
    fn effective_shm_mib_table() {
        // (requested, ceiling, effective): absent stays absent; the request wins below the ceiling; the ceiling wins
        // above.
        for (req, ceiling, want) in [
            (None, 1024, None),
            (Some(128), 1024, Some(128)),
            (Some(1024), 1024, Some(1024)),
            (Some(4096), 1024, Some(1024)),
            (Some(65536), 1024, Some(1024)),
            (Some(1), 1, Some(1)),
            (Some(64), 1, Some(1)),
            (Some(0), 1024, None),  // cannot exist (CHECK); treated as absent, never a 0Mi volume
            (Some(-5), 1024, None),
        ] {
            assert_eq!(effective_shm_mib(req, ceiling), want, "{req:?} under {ceiling}");
        }
    }

    #[test]
    fn no_shm_volume_or_mount_without_shm_mib() {
        let spec = spec_with_ceiling(&tool(), &BTreeMap::new(), 2048);
        assert!(volume(&spec, "shm").is_none());
        let mounts = spec["spec"]["template"]["spec"]["containers"][0]["volumeMounts"].as_array().unwrap();
        assert!(mounts.iter().all(|m| m["name"] != "shm" && m["mountPath"] != "/dev/shm"));
        let names: Vec<_> = spec["spec"]["template"]["spec"]["volumes"]
            .as_array().unwrap().iter().map(|v| v["name"].as_str().unwrap().to_string()).collect();
        assert_eq!(names, ["token", "scratch"], "exactly today's volumes");
    }

    #[test]
    fn shm_mib_adds_a_memory_backed_volume_last_and_a_mount_on_the_tool_container_only() {
        let mut t = tool();
        t.needs_workspace = true;
        t.shm_mib = Some(128);
        let spec = spec_with_egress_for(&t, None, Some(1024), None);
        let pod = &spec["spec"]["template"]["spec"];
        let volumes = pod["volumes"].as_array().unwrap();
        assert_eq!(volumes[0]["name"], "token", "volumes[0] stays the token");
        assert_eq!(
            volumes.last().unwrap(),
            &serde_json::json!({"name": "shm", "emptyDir": {"medium": "Memory", "sizeLimit": "128Mi"}}),
            "memory-backed, appended after scratch"
        );
        let names: Vec<_> = volumes.iter().map(|v| v["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["token", "workspace", "scratch", "shm"]);
        let mounts = pod["containers"][0]["volumeMounts"].as_array().unwrap();
        assert_eq!(
            mounts.iter().filter(|m| m["name"] == "shm").collect::<Vec<_>>(),
            vec![&serde_json::json!({"name": "shm", "mountPath": "/dev/shm"})]
        );
        let init_mounts = pod["initContainers"][0]["volumeMounts"].as_array().unwrap();
        assert!(init_mounts.iter().all(|m| m["name"] != "shm"), "the init container gets no shm mount");
        assert_eq!(pod["containers"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn the_shm_size_is_the_request_or_the_ceiling() {
        let mut t = tool();
        let size = |t: &ToolManifestRow, ceiling: u32| -> String {
            let spec = spec_with_shm_ceiling(t, ceiling);
            volume(&spec, "shm").unwrap()["emptyDir"]["sizeLimit"].as_str().unwrap().to_string()
        };
        t.shm_mib = Some(512);
        assert_eq!(size(&t, 1024), "512Mi");
        t.shm_mib = Some(4096);
        assert_eq!(size(&t, 1024), "1024Mi", "clamped to the ceiling");
        assert_eq!(size(&t, 65536), "4096Mi", "a raised ceiling takes effect without re-registering");
        assert_eq!(size(&t, 100), "100Mi");
    }

    #[test]
    fn run_as_shm_and_an_egress_profile_compose() {
        let mut t = tool();
        t.run_as = run_as(1000, 1000);
        t.shm_mib = Some(128);
        let p = profile(serde_json::json!({"ping": true, "capabilities": ["NET_RAW"]}));
        let spec = spec_with_egress_for(&t, Some(&p), None, None);
        let pod = &spec["spec"]["template"]["spec"];
        assert_eq!(pod["securityContext"]["runAsUser"], 1000);
        assert_eq!(pod["securityContext"]["fsGroup"], 1000);
        assert_eq!(
            pod["securityContext"]["sysctls"],
            serde_json::json!([{"name": "net.ipv4.ping_group_range", "value": "0 2147483647"}]),
            "the ping range covers every declarable gid"
        );
        assert_eq!(
            pod["containers"][0]["securityContext"]["capabilities"],
            serde_json::json!({"drop": ["ALL"], "add": ["NET_RAW"]})
        );
        assert_eq!(pod["volumes"].as_array().unwrap().last().unwrap()["name"], "shm");
    }

    #[test]
    fn effective_scratch_mib_table() {
        // (requested, ceiling, effective): the default is 256; the explicit value wins below the ceiling; the ceiling wins above.
        for (req, ceiling, want) in [
            (None, 2048, 256),
            (Some(512), 2048, 512),
            (Some(2048), 2048, 2048),
            (Some(4096), 2048, 2048),
            (Some(65536), 2048, 2048),
            (None, 128, 128),     // a ceiling below 256 clamps the default too
            (Some(64), 128, 64),
            (Some(1), 1, 1),
            (None, 1, 1),
            (Some(0), 2048, 256), // cannot exist (CHECK); treated as the default, never 0Mi
            (Some(-5), 2048, 256),
        ] {
            assert_eq!(effective_scratch_mib(req, ceiling), want, "{req:?} under {ceiling}");
        }
    }

    #[test]
    fn every_tool_job_gets_a_scratch_volume_a_tmp_mount_and_home_and_tmpdir_last() {
        // Positive control with every optional part present, so "last" is not an accident of an empty env.
        let mut t = tool();
        t.uses = kubeclaw_store::registry::Uses { llm: true, ..Default::default() };
        let mut envs = BTreeMap::new();
        envs.insert("ANTHROPIC_BASE_URL".to_string(), "http://broker/kubeclaw-gateway".to_string());
        let spec = spec_json(&t, &envs, true, true);
        let pod = &spec["spec"]["template"]["spec"];
        let volumes = pod["volumes"].as_array().unwrap();
        assert_eq!(volumes[0]["name"], "token", "volumes[0] stays the token");
        assert_eq!(volumes[0]["secret"]["secretName"], "kubeclaw-tool-token-job-1");
        assert_eq!(
            volumes.last().unwrap(),
            &serde_json::json!({"name": "scratch", "emptyDir": {"sizeLimit": "256Mi"}}),
            "disk-backed (no `medium`), sized to the default"
        );
        let c = &pod["containers"][0];
        let mounts = c["volumeMounts"].as_array().unwrap();
        assert_eq!(
            mounts.iter().filter(|m| m["name"] == "scratch").collect::<Vec<_>>(),
            vec![&serde_json::json!({"name": "scratch", "mountPath": "/tmp"})]
        );
        let env = c["env"].as_array().unwrap();
        let n = env.len();
        assert_eq!(env[n - 2], serde_json::json!({"name": "HOME", "value": "/tmp"}));
        assert_eq!(env[n - 1], serde_json::json!({"name": "TMPDIR", "value": "/tmp"}));
        assert!(env.len() > 2, "the earlier entries (base-url, delegation) are still there");
    }

    #[test]
    fn the_scratch_env_wins_over_a_same_named_catalog_env() {
        let mut envs = BTreeMap::new();
        envs.insert("HOME".to_string(), "/root".to_string());
        envs.insert("TMPDIR".to_string(), "/var/tmp".to_string());
        envs.insert("ANTHROPIC_BASE_URL".to_string(), "http://broker/kubeclaw-gateway".to_string());
        let env = spec_json(&tool(), &envs, false, false)["spec"]["template"]["spec"]["containers"][0]["env"]
            .as_array()
            .unwrap()
            .clone();
        for name in ["HOME", "TMPDIR"] {
            let all: Vec<_> = env.iter().filter(|e| e["name"] == name).collect();
            assert_eq!(all.len(), 1, "{name} appears exactly once (no duplicate for admission policies)");
            assert_eq!(all[0]["value"], "/tmp");
        }
        assert!(env.iter().any(|e| e["name"] == "ANTHROPIC_BASE_URL"), "other catalog envs are kept");
        assert_eq!(env.last().unwrap()["name"], "TMPDIR");
    }

    #[test]
    fn the_scratch_size_is_the_default_the_explicit_value_or_the_ceiling() {
        let mut t = tool();
        assert_eq!(scratch_size(&spec_with_ceiling(&t, &BTreeMap::new(), 2048)), "256Mi");
        t.scratch_mib = Some(512);
        assert_eq!(scratch_size(&spec_with_ceiling(&t, &BTreeMap::new(), 2048)), "512Mi");
        t.scratch_mib = Some(4096);
        assert_eq!(scratch_size(&spec_with_ceiling(&t, &BTreeMap::new(), 2048)), "2048Mi", "clamped to the ceiling");
        assert_eq!(scratch_size(&spec_with_ceiling(&t, &BTreeMap::new(), 65536)), "4096Mi", "a raised ceiling takes effect");
    }

    #[test]
    fn a_ceiling_below_the_default_clamps_the_default_too() {
        assert_eq!(scratch_size(&spec_with_ceiling(&tool(), &BTreeMap::new(), 100)), "100Mi");
    }

    #[test]
    fn the_workspace_init_container_gets_no_scratch_mount_and_the_workspace_volume_is_unchanged() {
        let mut t = tool();
        t.needs_workspace = true;
        let mut inv = invocation();
        inv.workspace = format!("/workspace/{}", inv.turn_id);
        let job = build_job_spec(
            "kubeclaw", "job-1", &t, &inv, "job-1-token", &BTreeMap::new(), "10.96.0.53",
            "kubeclaw-coordinator:e2e", Some(1024), false, false,
        )
        .unwrap();
        let v = as_json(&job);
        let pod = &v["spec"]["template"]["spec"];
        let init_mounts = pod["initContainers"][0]["volumeMounts"].as_array().unwrap();
        assert_eq!(init_mounts.len(), 1, "only the workspace mount");
        assert!(init_mounts.iter().all(|m| m["name"] != "scratch"));
        assert!(pod["initContainers"][0]["env"].is_null(), "no HOME/TMPDIR on the init container");
        let volumes = pod["volumes"].as_array().unwrap();
        let names: Vec<&str> = volumes.iter().map(|v| v["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["token", "workspace", "scratch"], "scratch is appended last");
        assert_eq!(
            volumes[1]["emptyDir"]["sizeLimit"],
            serde_json::json!((1024 + 1024 * 1024).to_string()),
            "the workspace sizing contract is untouched"
        );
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
            "10.96.0.53",
            "kubeclaw-coordinator:e2e",
            None,
            false,
            false,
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
            "10.96.0.53",
            "kubeclaw-coordinator:e2e",
            None,
            false,
            false,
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
    fn needs_workspace_true_with_attachments_adds_the_hardened_init_container() {
        let mut t = tool();
        t.needs_workspace = true;
        // Mirrors real production shape (`turn/mod.rs`'s
        // `workspace: format!("/workspace/{}", ctx.turn_id.0)`), not the
        // bare "/workspace" the shared `invocation()` fixture uses for
        // every other test in this module -- this is the one test that
        // asserts the exact turn-scoped init-container path (A5), so it
        // needs a turn-scoped `workspace` to assert against.
        let mut inv = invocation();
        inv.workspace = format!("/workspace/{}", inv.turn_id);
        let job = build_job_spec(
            "kubeclaw",
            "job-1",
            &t,
            &inv,
            "job-1-token",
            &BTreeMap::new(),
            "10.96.0.53",
            "kubeclaw-coordinator:e2e",
            Some(1024),
            false,
            false,
        )
        .expect("valid spec");
        let v = as_json(&job);
        let init_containers = v["spec"]["template"]["spec"]["initContainers"]
            .as_array()
            .expect("initContainers must be present when attachments exist");
        assert_eq!(init_containers.len(), 1);
        let init = &init_containers[0];
        assert_eq!(init["name"], serde_json::json!("kubeclaw-workspace-init"));
        assert_eq!(init["image"], serde_json::json!("kubeclaw-coordinator:e2e"));
        assert_eq!(
            init["args"],
            serde_json::json!(["unpack-workspace", "/workspace/turn-00000001/attachments"])
        );
        assert_eq!(
            init["securityContext"]["readOnlyRootFilesystem"],
            serde_json::json!(true)
        );
        assert_eq!(
            init["securityContext"]["allowPrivilegeEscalation"],
            serde_json::json!(false)
        );
        assert_eq!(
            init["securityContext"]["capabilities"]["drop"],
            serde_json::json!(["ALL"])
        );
        // R-TA3: requests == limits on both cpu and memory, so this
        // container can never downgrade a tool pod's QoS class away from
        // `Guaranteed` (Kubernetes computes QoS over every container in
        // the pod, init containers included).
        assert_eq!(
            init["resources"]["requests"]["cpu"],
            serde_json::json!("200m")
        );
        assert_eq!(
            init["resources"]["requests"]["memory"],
            serde_json::json!("128Mi")
        );
        assert_eq!(
            init["resources"]["limits"]["cpu"],
            serde_json::json!("200m")
        );
        assert_eq!(
            init["resources"]["limits"]["memory"],
            serde_json::json!("128Mi")
        );
        let mounts = init["volumeMounts"].as_array().unwrap();
        assert_eq!(
            mounts.len(),
            1,
            "no token mount, no base_url_envs mount on the init container"
        );
        assert_eq!(
            mounts[0]["mountPath"],
            serde_json::json!("/workspace/turn-00000001")
        );

        let volumes = v["spec"]["template"]["spec"]["volumes"].as_array().unwrap();
        let workspace_vol = volumes
            .iter()
            .find(|vo| vo["name"] == serde_json::json!("workspace"))
            .unwrap();
        assert_eq!(
            workspace_vol["emptyDir"]["sizeLimit"],
            serde_json::json!((1024 + 1024 * 1024).to_string())
        );
    }

    /// A6/A7: the actual regression guard -- today's two existing tests
    /// (`needs_workspace_true_mounts_an_emptydir_at_workspace`,
    /// `needs_workspace_false_mounts_no_workspace_volume`) never
    /// exercised "needs_workspace: true AND no attachments this call"
    /// at all. This is the common case for any workspace tool called
    /// on a turn with no attachments, and with `WorkspaceSizing::None` (the pre-C1 `None`: background, `build_job_spec`)
    /// it must add no initContainers key and no workspace sizeLimit (the scratch volume is the only addition).
    /// The foreground path sizes such a call instead (`workspace_size_limit_without_attachments_is_one_mib`).
    #[test]
    fn needs_workspace_true_with_no_attachments_adds_no_init_container_and_no_size_limit() {
        let mut t = tool();
        t.needs_workspace = true;
        let job = build_job_spec(
            "kubeclaw",
            "job-1",
            &t,
            &invocation(),
            "job-1-token",
            &BTreeMap::new(),
            "10.96.0.53",
            "kubeclaw-coordinator:e2e",
            None,
            false,
            false,
        )
        .expect("valid spec");
        let v = as_json(&job);
        assert!(
            v["spec"]["template"]["spec"]["initContainers"].is_null(),
            "no attachments this call must mean no initContainers at all"
        );
        let volumes = v["spec"]["template"]["spec"]["volumes"].as_array().unwrap();
        let workspace_vol = volumes
            .iter()
            .find(|vo| vo["name"] == serde_json::json!("workspace"))
            .unwrap();
        assert!(
            workspace_vol["emptyDir"].get("sizeLimit").is_none(),
            "a background (or warm) call with no attachments has no sizeLimit (WorkspaceSizing::None)"
        );
    }

    /// E3 R1: a tool Job carries its egress job id as an annotation (the task id for a background Job), never a label.
    #[test]
    fn a_tool_job_pod_carries_the_job_id_annotation_foreground_and_background() {
        let id = uuid::Uuid::from_u128(0xabc);
        let mut inv = invocation();
        inv.job_id = Some(id);
        let build = |inv: &ToolInvocation, bg: Option<&BackgroundSpec>| {
            as_json(
                &build_job_spec_with(
                    "kubeclaw", "job-1", &tool(), inv, "tok", &BTreeMap::new(), "10.96.0.53", "img", WorkspaceSizing::None, false, false, bg,
                    crate::config::DEFAULT_TOOL_SCRATCH_MAX_MIB, crate::config::DEFAULT_TOOL_SHM_MAX_MIB, None, EgressChoice::None,
                )
                .unwrap(),
            )
        };
        let v = build(&inv, None);
        assert_eq!(v["spec"]["template"]["metadata"]["annotations"]["kubeclaw.io/job-id"], id.to_string());
        assert!(v["spec"]["template"]["metadata"]["labels"].get("kubeclaw.io/job-id").is_none());
        let v = build(&invocation(), None);
        assert!(v["spec"]["template"]["metadata"].get("annotations").is_none(), "no id, no annotation");
        let bg = BackgroundSpec { task_id: id.to_string(), deadline_seconds: 100 };
        let v = build(&invocation(), Some(&bg));
        assert_eq!(v["spec"]["template"]["metadata"]["annotations"]["kubeclaw.io/job-id"], id.to_string());
    }

    /// C1: a foreground Job is reaped by the TTL-after-finished controller and labelled so; background keeps its own.
    #[test]
    fn foreground_job_has_ttl_and_source_label() {
        let job = build_job_spec(
            "kubeclaw", "job-1", &tool(), &invocation(), "job-1-token", &BTreeMap::new(),
            "10.96.0.53", "kubeclaw-coordinator:e2e", None, false, false,
        )
        .expect("valid spec");
        let v = as_json(&job);
        assert_eq!(v["spec"]["ttlSecondsAfterFinished"], 300);
        assert_eq!(v["metadata"]["labels"]["kubeclaw.io/source"], "foreground");
        assert_eq!(v["metadata"]["labels"], with_source(&v["spec"]["template"]["metadata"]["labels"], "foreground", None));
        assert_eq!(v["metadata"]["labels"]["kubeclaw.io/tool"], "http_get", "`kubectl get jobs -l kubeclaw.io/tool=X` must keep selecting the Job");
        let bg = BackgroundSpec { task_id: "t".into(), deadline_seconds: 100 };
        let job = build_job_spec_with(
            "kubeclaw", "job-1", &tool(), &invocation(), "job-1-token", &BTreeMap::new(),
            "10.96.0.53", "kubeclaw-coordinator:e2e", WorkspaceSizing::None, false, false, Some(&bg), 256, 128, None, EgressChoice::None,
        )
        .expect("valid spec");
        let v = as_json(&job);
        assert_eq!(v["spec"]["ttlSecondsAfterFinished"], 3600);
        assert_eq!(v["metadata"]["labels"]["kubeclaw.io/source"], "background");
        assert_eq!(v["metadata"]["labels"], with_source(&v["spec"]["template"]["metadata"]["labels"], "background", Some("t")));
    }

    /// The Job's own labels: the pod template's labels (which Kubernetes would otherwise copy only onto a label-less Job) with
    /// `kubeclaw.io/source` overridden, plus the task id for a background Job.
    fn with_source(template: &serde_json::Value, source: &str, task: Option<&str>) -> serde_json::Value {
        let mut l = template.clone();
        l["kubeclaw.io/source"] = serde_json::json!(source);
        if let Some(t) = task {
            l["kubeclaw.io/task-id"] = serde_json::json!(t);
        }
        l
    }

    /// C1: a foreground call with no attachments still bounds the workspace, and adds no init container; a call whose
    /// attachments are all zero bytes still gets the init container (unchanged from before C1).
    #[test]
    fn workspace_size_limit_without_attachments_is_one_mib() {
        let mut t = tool();
        t.needs_workspace = true;
        let job = build_job_spec_with(
            "kubeclaw", "job-1", &t, &invocation(), "job-1-token", &BTreeMap::new(),
            "10.96.0.53", "kubeclaw-coordinator:e2e", WorkspaceSizing::Sized { bytes: 0, unpack: false }, false, false,
            None, 256, 128, None, EgressChoice::None,
        )
        .expect("valid spec");
        let v = as_json(&job);
        let vols = v["spec"]["template"]["spec"]["volumes"].as_array().unwrap();
        let ws = vols.iter().find(|vo| vo["name"] == "workspace").unwrap();
        assert_eq!(ws["emptyDir"]["sizeLimit"], "1048576");
        assert!(v["spec"]["template"]["spec"]["initContainers"].is_null(), "nothing to unpack, no init container");
        // Zero-byte attachments (Some(0), unpack): the init container and the 1 MiB limit, exactly as before.
        let job = build_job_spec_with(
            "kubeclaw", "job-1", &t, &invocation(), "job-1-token", &BTreeMap::new(),
            "10.96.0.53", "kubeclaw-coordinator:e2e", WorkspaceSizing::Sized { bytes: 0, unpack: true }, false, false, None, 256, 128, None, EgressChoice::None,
        )
        .expect("valid spec");
        let v = as_json(&job);
        let inits = v["spec"]["template"]["spec"]["initContainers"].as_array().expect("an init container");
        assert_eq!(inits[0]["name"], super::WORKSPACE_INIT_CONTAINER_NAME);
        let vols = v["spec"]["template"]["spec"]["volumes"].as_array().unwrap();
        let ws = vols.iter().find(|vo| vo["name"] == "workspace").unwrap();
        assert_eq!(ws["emptyDir"]["sizeLimit"], "1048576");
    }

    /// NetworkPolicy regression guard (A1): adding the init container
    /// must never change the pod's own selector-relevant labels,
    /// serviceAccount posture, or DNS pinning -- re-run the EXISTING
    /// assertions these other tests already make, now against a spec
    /// that also carries the init container.
    #[test]
    fn the_init_container_changes_nothing_about_the_pods_networkpolicy_selectors() {
        let mut t = tool();
        t.needs_workspace = true;
        let job = build_job_spec(
            "kubeclaw",
            "job-1",
            &t,
            &invocation(),
            "job-1-token",
            &BTreeMap::new(),
            "10.96.0.53",
            "kubeclaw-coordinator:e2e",
            Some(1024),
            false,
            false,
        )
        .expect("valid spec");
        let v = as_json(&job);
        let pod_spec = &v["spec"]["template"]["spec"];
        let labels = v["spec"]["template"]["metadata"]["labels"].clone();
        assert_eq!(labels["kubeclaw.io/workload"], serde_json::json!("true"));
        assert_eq!(labels["kubeclaw.io/tier"], serde_json::json!("t3"));
        assert_eq!(
            pod_spec["automountServiceAccountToken"],
            serde_json::json!(false)
        );
        assert_eq!(pod_spec["dnsPolicy"], serde_json::json!("None"));
        assert_eq!(
            pod_spec["dnsConfig"]["nameservers"],
            serde_json::json!(["10.96.0.53"])
        );
    }

    /// R99 guard: pin the exact args so a future refactor can't
    /// accidentally drop the subcommand and start the full coordinator
    /// server inside this pod.
    #[test]
    fn the_init_container_always_runs_the_unpack_workspace_subcommand_not_the_bare_binary() {
        let mut t = tool();
        t.needs_workspace = true;
        let job = build_job_spec(
            "kubeclaw",
            "job-1",
            &t,
            &invocation(),
            "job-1-token",
            &BTreeMap::new(),
            "10.96.0.53",
            "kubeclaw-coordinator:e2e",
            Some(1),
            false,
            false,
        )
        .expect("valid spec");
        let v = as_json(&job);
        let init = &v["spec"]["template"]["spec"]["initContainers"][0];
        let args = init["args"].as_array().unwrap();
        assert_eq!(args[0], serde_json::json!("unpack-workspace"));
    }

    #[test]
    fn the_pod_pins_the_restricted_dns_ip_instead_of_using_cluster_default_dns() {
        // Regression test (Task 10): the shared workload NetworkPolicy
        // (e2e/manifests/networkpolicy.yaml) only permits DNS egress to
        // the restricted-dns Pod, never to kube-system's kube-dns -- a Job
        // spec with no dnsPolicy/dnsConfig defaults to "ClusterFirst"
        // (kube-dns), so every tool would silently fail to resolve its own
        // TOOL_BASE_URL hostname. Nothing in this file's other spec_tests
        // (none of which touch a live cluster) could ever have caught
        // that; it only showed up once a real turn tried to call a real
        // tool through a real NetworkPolicy.
        let job = build_job_spec(
            "kubeclaw",
            "job-1",
            &tool(),
            &invocation(),
            "job-1-token",
            &BTreeMap::new(),
            "10.96.0.53",
            "kubeclaw-coordinator:e2e",
            None,
            false,
            false,
        )
        .expect("valid spec");
        let v = as_json(&job);
        let pod_spec = &v["spec"]["template"]["spec"];
        assert_eq!(pod_spec["dnsPolicy"], serde_json::json!("None"));
        assert_eq!(
            pod_spec["dnsConfig"]["nameservers"],
            serde_json::json!(["10.96.0.53"])
        );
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
            "10.96.0.53",
            "kubeclaw-coordinator:e2e",
            None,
            false,
            false,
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
            "10.96.0.53",
            "kubeclaw-coordinator:e2e",
            None,
            false,
            false,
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
            "10.96.0.53",
            "kubeclaw-coordinator:e2e",
            None,
            false,
            false,
        )
        .expect("valid spec");
        let v = as_json(&job);
        assert_eq!(
            v["spec"]["template"]["spec"]["restartPolicy"],
            serde_json::json!("Never")
        );
        assert_eq!(v["spec"]["backoffLimit"], serde_json::json!(0));
    }

    /// The pod recorder writes the address of the Job's one pod, so no Job shape may let Kubernetes start a second pod.
    #[test]
    fn every_job_shape_has_backoff_limit_zero() {
        let id = uuid::Uuid::from_u128(5);
        let bg = BackgroundSpec { task_id: "t".into(), deadline_seconds: 3600 };
        let sized = |unpack| WorkspaceSizing::Sized { bytes: 10, unpack };
        let mut managed = invocation();
        managed.mounts = vec![crate::jobs::VolumeMount {
            claim: crate::jobs::volume_pvc_name(id),
            path: "/data".into(),
            read_only: false,
            volume_id: Some(id),
        }];
        let sandbox = super::sandbox_tests::sandbox_row(crate::jobs::SandboxNetwork::None, None);
        let shapes: Vec<(&str, ToolManifestRow, ToolInvocation, WorkspaceSizing, Option<&BackgroundSpec>)> = vec![
            ("foreground", tool(), invocation(), WorkspaceSizing::None, None),
            ("sandbox", sandbox, invocation(), WorkspaceSizing::None, None),
            ("background", tool(), invocation(), WorkspaceSizing::None, Some(&bg)),
            ("managed volume", tool(), managed, WorkspaceSizing::None, None),
            ("attachments", tool(), invocation(), sized(true), None),
            ("background with attachments", tool(), invocation(), sized(true), Some(&bg)),
        ];
        for (name, t, inv, sizing, bg) in shapes {
            let job = build_job_spec_with(
                "ns",
                "job-1",
                &t,
                &inv,
                "tok",
                &BTreeMap::new(),
                "10.96.0.53",
                "img",
                sizing,
                false,
                false,
                bg,
                crate::config::DEFAULT_TOOL_SCRATCH_MAX_MIB,
                crate::config::DEFAULT_TOOL_SHM_MAX_MIB,
                None,
                EgressChoice::None,
            )
            .unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(as_json(&job)["spec"]["backoffLimit"], serde_json::json!(0), "{name}");
        }
    }

    /// The exact Pod status a live cluster emits when `activeDeadlineSeconds`
    /// kills a Job whose container never started (image pull stuck). Captured
    /// verbatim from a minikube run: Kubernetes synthesises a `terminated`
    /// state with `startedAt: null`, so any check of the form
    /// `terminated.is_some()` wrongly concludes the container ran, and
    /// `wait_for_pod` then attaches to a Pod with nothing to attach to --
    /// the apiserver answers the WebSocket upgrade with a 500 and a genuine
    /// tool timeout is misreported as an attach failure.
    #[test]
    fn a_container_killed_before_it_ever_started_has_not_really_run() {
        let pod: k8s_openapi::api::core::v1::Pod = serde_json::from_value(serde_json::json!({
            "status": {
                "phase": "Failed",
                "containerStatuses": [{
                    "name": "tool",
                    "image": "kubeclaw-e2e-nonexistent-image:e2e",
                    "imageID": "",
                    "ready": false,
                    "restartCount": 0,
                    "started": false,
                    "state": {"terminated": {
                        "exitCode": 137,
                        "finishedAt": null,
                        "startedAt": null,
                        "reason": "ContainerStatusUnknown",
                        "message": "The container could not be located when the pod was terminated"
                    }}
                }]
            }
        }))
        .expect("captured Pod JSON should deserialize");
        assert!(
            !container_has_really_run(&pod),
            "a terminated state with startedAt: null means the container never ran"
        );
    }

    /// Positive control for the test above: without this, that assertion
    /// would also pass if `container_has_really_run` had simply stopped
    /// returning true for anything at all.
    #[test]
    fn a_container_that_genuinely_ran_and_exited_has_really_run() {
        let pod: k8s_openapi::api::core::v1::Pod = serde_json::from_value(serde_json::json!({
            "status": {
                "phase": "Succeeded",
                "containerStatuses": [{
                    "name": "tool",
                    "image": "tool-http-get:e2e",
                    "imageID": "docker://sha256:abc",
                    "ready": false,
                    "restartCount": 0,
                    "started": false,
                    "state": {"terminated": {
                        "exitCode": 0,
                        "startedAt": "2026-09-14T10:00:00Z",
                        "finishedAt": "2026-09-14T10:00:02Z",
                        "reason": "Completed"
                    }}
                }]
            }
        }))
        .expect("captured Pod JSON should deserialize");
        assert!(container_has_really_run(&pod));
    }

    /// A still-Pending Pod (the common case this loop waits through) must
    /// not be mistaken for one whose container is up.
    #[test]
    fn a_pending_container_waiting_on_an_image_pull_has_not_really_run() {
        let pod: k8s_openapi::api::core::v1::Pod = serde_json::from_value(serde_json::json!({
            "status": {
                "phase": "Pending",
                "containerStatuses": [{
                    "name": "tool",
                    "image": "kubeclaw-e2e-nonexistent-image:e2e",
                    "imageID": "",
                    "ready": false,
                    "restartCount": 0,
                    "started": false,
                    "state": {"waiting": {"reason": "ImagePullBackOff"}}
                }]
            }
        }))
        .expect("captured Pod JSON should deserialize");
        assert!(!container_has_really_run(&pod));
    }

    /// A running container is the ordinary success path.
    #[test]
    fn a_running_container_has_really_run() {
        let pod: k8s_openapi::api::core::v1::Pod = serde_json::from_value(serde_json::json!({
            "status": {
                "phase": "Running",
                "containerStatuses": [{
                    "name": "tool",
                    "image": "tool-http-get:e2e",
                    "imageID": "docker://sha256:abc",
                    "ready": true,
                    "restartCount": 0,
                    "started": true,
                    "state": {"running": {"startedAt": "2026-09-14T10:00:00Z"}}
                }]
            }
        }))
        .expect("captured Pod JSON should deserialize");
        assert!(container_has_really_run(&pod));
    }

    /// The exact Pod status shape a live cluster produces once the kernel
    /// OOM killer kills a container for exceeding its memory limit
    /// (architecture spec §7.2): a genuine `startedAt` (unlike the
    /// killed-before-it-ever-started case above), `exitCode: 137`, and
    /// `reason: "OOMKilled"`.
    #[test]
    fn terminated_exit_reads_the_oom_killed_reason_and_exit_code() {
        let pod: k8s_openapi::api::core::v1::Pod = serde_json::from_value(serde_json::json!({
            "status": {
                "phase": "Failed",
                "containerStatuses": [{
                    "name": "tool",
                    "image": "tool-http-get:e2e",
                    "imageID": "docker://sha256:abc",
                    "ready": false,
                    "restartCount": 0,
                    "started": false,
                    "state": {"terminated": {
                        "exitCode": 137,
                        "startedAt": "2026-09-14T10:00:00Z",
                        "finishedAt": "2026-09-14T10:00:01Z",
                        "reason": "OOMKilled",
                        "message": "OOMKilled"
                    }}
                }]
            }
        }))
        .expect("captured Pod JSON should deserialize");
        assert_eq!(
            terminated_exit(&pod),
            Some((137, Some("OOMKilled".to_string())))
        );
    }

    /// Positive control: an ordinary successful completion's exit code and
    /// (absent) reason must still come through, not just the OOM case.
    #[test]
    fn terminated_exit_reads_a_normal_completion_too() {
        let pod: k8s_openapi::api::core::v1::Pod = serde_json::from_value(serde_json::json!({
            "status": {
                "phase": "Succeeded",
                "containerStatuses": [{
                    "name": "tool",
                    "image": "tool-http-get:e2e",
                    "imageID": "docker://sha256:abc",
                    "ready": false,
                    "restartCount": 0,
                    "started": false,
                    "state": {"terminated": {
                        "exitCode": 0,
                        "startedAt": "2026-09-14T10:00:00Z",
                        "finishedAt": "2026-09-14T10:00:02Z",
                        "reason": "Completed"
                    }}
                }]
            }
        }))
        .expect("captured Pod JSON should deserialize");
        assert_eq!(
            terminated_exit(&pod),
            Some((0, Some("Completed".to_string())))
        );
    }

    /// A11/r2 concern 1: the discriminator `wait_for_init_container`
    /// polls against. A still-Running init container is the ordinary
    /// "ready to attach and feed" state.
    #[test]
    fn a_running_init_container_is_running_not_terminated() {
        let pod: k8s_openapi::api::core::v1::Pod = serde_json::from_value(serde_json::json!({
            "status": {
                "phase": "Pending",
                "initContainerStatuses": [{
                    "name": "kubeclaw-workspace-init",
                    "image": "kubeclaw-coordinator:e2e",
                    "imageID": "",
                    "ready": false,
                    "restartCount": 0,
                    "started": true,
                    "state": {"running": {"startedAt": "2026-09-30T10:00:00Z"}}
                }]
            }
        }))
        .expect("captured Pod JSON should deserialize");
        assert!(init_container_running(&pod, "kubeclaw-workspace-init"));
        assert_eq!(
            init_container_terminated(&pod, "kubeclaw-workspace-init"),
            None
        );
    }

    /// A11/r2 concern 1, the fast-fail case this wait exists for: a bad
    /// image digest, a `CreateContainerConfigError`, or the
    /// `unpack-workspace` binary crashing on startup all surface as the
    /// init container reaching `terminated` before the coordinator ever
    /// gets to attach. UNLIKE `container_has_really_run`'s `started_at`
    /// discriminator, this must NOT distinguish a synthetic
    /// "killed before it ever ran" terminated state from a genuine
    /// run-then-exit -- both mean "never going to reach Running," so
    /// both must fast-fail here rather than loop out the full outer
    /// timeout.
    #[test]
    fn a_terminated_init_container_is_not_running_and_its_exit_is_reported() {
        let pod: k8s_openapi::api::core::v1::Pod = serde_json::from_value(serde_json::json!({
            "status": {
                "phase": "Pending",
                "initContainerStatuses": [{
                    "name": "kubeclaw-workspace-init",
                    "image": "kubeclaw-coordinator:e2e",
                    "imageID": "",
                    "ready": false,
                    "restartCount": 0,
                    "started": false,
                    "state": {"terminated": {
                        "exitCode": 1,
                        "startedAt": null,
                        "finishedAt": null,
                        "reason": "CreateContainerConfigError",
                        "message": "bad image digest"
                    }}
                }]
            }
        }))
        .expect("captured Pod JSON should deserialize");
        assert!(!init_container_running(&pod, "kubeclaw-workspace-init"));
        assert_eq!(
            init_container_terminated(&pod, "kubeclaw-workspace-init"),
            Some((1, Some("CreateContainerConfigError".to_string())))
        );
    }

    /// A still-waiting init container (the common case this wait polls
    /// through, e.g. an image pull in progress) must not be mistaken for
    /// either Running or Terminated.
    #[test]
    fn a_waiting_init_container_is_neither_running_nor_terminated() {
        let pod: k8s_openapi::api::core::v1::Pod = serde_json::from_value(serde_json::json!({
            "status": {
                "phase": "Pending",
                "initContainerStatuses": [{
                    "name": "kubeclaw-workspace-init",
                    "image": "kubeclaw-coordinator:e2e",
                    "imageID": "",
                    "ready": false,
                    "restartCount": 0,
                    "started": false,
                    "state": {"waiting": {"reason": "ImagePullBackOff"}}
                }]
            }
        }))
        .expect("captured Pod JSON should deserialize");
        assert!(!init_container_running(&pod, "kubeclaw-workspace-init"));
        assert_eq!(
            init_container_terminated(&pod, "kubeclaw-workspace-init"),
            None
        );
    }

    /// Looked up by NAME, not position: a pod's `initContainerStatuses`
    /// entry for a different container must never be mistaken for this
    /// one's state.
    #[test]
    fn init_container_status_is_looked_up_by_name_not_position() {
        let pod: k8s_openapi::api::core::v1::Pod = serde_json::from_value(serde_json::json!({
            "status": {
                "phase": "Pending",
                "initContainerStatuses": [{
                    "name": "some-other-init-container",
                    "image": "other:e2e",
                    "imageID": "",
                    "ready": false,
                    "restartCount": 0,
                    "started": true,
                    "state": {"running": {"startedAt": "2026-09-30T10:00:00Z"}}
                }]
            }
        }))
        .expect("captured Pod JSON should deserialize");
        assert!(!init_container_running(&pod, "kubeclaw-workspace-init"));
        assert_eq!(
            init_container_terminated(&pod, "kubeclaw-workspace-init"),
            None
        );
    }

    /// Fix round 1 (task-3-spec-review.md finding 3): a Terminated state
    /// with `exitCode: 0` must still be reported as Terminated (and not
    /// mistaken for Running) -- the spec review notes this specific race
    /// (the init container reaching EOF/exit 0 before the coordinator
    /// ever observes it Running) is believed unreachable in practice
    /// (`unpack-workspace` blocks on a stdin read only the coordinator's
    /// own attach can satisfy), but the discriminator itself must not
    /// special-case exit code -- `init_container_terminated` reports
    /// whatever exit code the state carries, zero included.
    #[test]
    fn a_terminated_init_container_with_exit_code_zero_is_still_terminated() {
        let pod: k8s_openapi::api::core::v1::Pod = serde_json::from_value(serde_json::json!({
            "status": {
                "phase": "Pending",
                "initContainerStatuses": [{
                    "name": "kubeclaw-workspace-init",
                    "image": "kubeclaw-coordinator:e2e",
                    "imageID": "",
                    "ready": false,
                    "restartCount": 0,
                    "started": false,
                    "state": {"terminated": {
                        "exitCode": 0,
                        "startedAt": null,
                        "finishedAt": "2026-09-30T10:00:01Z",
                        "reason": "Completed"
                    }}
                }]
            }
        }))
        .expect("captured Pod JSON should deserialize");
        assert!(!init_container_running(&pod, "kubeclaw-workspace-init"));
        assert_eq!(
            init_container_terminated(&pod, "kubeclaw-workspace-init"),
            Some((0, Some("Completed".to_string())))
        );
    }

    /// Fix round 1 (task-3-spec-review.md finding 3): the "not yet
    /// present" case -- a freshly-created Pod whose status hasn't been
    /// populated with `initContainerStatuses` at all yet (as opposed to
    /// an entry existing in a `waiting` state). `wait_for_init_container`
    /// must keep polling here, not panic or misclassify.
    #[test]
    fn a_pod_with_no_init_container_statuses_yet_is_neither_running_nor_terminated() {
        let pod: k8s_openapi::api::core::v1::Pod = serde_json::from_value(serde_json::json!({
            "status": {
                "phase": "Pending"
            }
        }))
        .expect("captured Pod JSON should deserialize");
        assert!(!init_container_running(&pod, "kubeclaw-workspace-init"));
        assert_eq!(
            init_container_terminated(&pod, "kubeclaw-workspace-init"),
            None
        );
    }

    /// Final-review finding 1: the actual regression guard. The init
    /// container was fed successfully and later exits non-zero (e.g. an
    /// OS/fs-level fault inside `unpack-workspace`) WHILE the main "tool"
    /// container is still `Waiting: PodInitializing` -- before this fix,
    /// `classify_pod_wait`'s predecessor logic only recognized the main
    /// container's own state, so this fixture would have fallen through
    /// to "keep polling" forever (until the outer per-attempt timeout).
    /// `classify_pod_wait` must instead classify this as
    /// `InitFailedAfterFeed`, carrying the init container's real exit
    /// code/reason.
    #[test]
    fn classify_pod_wait_fast_fails_on_a_post_feed_non_zero_init_exit() {
        let pod: k8s_openapi::api::core::v1::Pod = serde_json::from_value(serde_json::json!({
            "metadata": { "name": "kubeclaw-tool-abc-1" },
            "status": {
                "phase": "Pending",
                "initContainerStatuses": [{
                    "name": "kubeclaw-workspace-init",
                    "image": "kubeclaw-coordinator:e2e",
                    "imageID": "",
                    "ready": false,
                    "restartCount": 0,
                    "started": false,
                    "state": {"terminated": {
                        "exitCode": 1,
                        "startedAt": "2026-09-30T10:00:00Z",
                        "finishedAt": "2026-09-30T10:00:01Z",
                        "reason": "Error",
                        "message": "failed to write attachment: no space left on device"
                    }}
                }],
                "containerStatuses": [{
                    "name": "tool",
                    "image": "tool-http-get:e2e",
                    "imageID": "",
                    "ready": false,
                    "restartCount": 0,
                    "started": false,
                    "state": {"waiting": {"reason": "PodInitializing"}}
                }]
            }
        }))
        .expect("captured Pod JSON should deserialize");
        let outcome = classify_pod_wait(&pod, "kubeclaw-workspace-init")
            .expect("classification must not error")
            .expect(
                "a post-feed non-zero init exit must be a terminal outcome, not 'keep polling'",
            );
        match outcome {
            PodWait::InitFailedAfterFeed {
                pod_name,
                exit_code,
                reason,
            } => {
                assert_eq!(pod_name, "kubeclaw-tool-abc-1");
                assert_eq!(exit_code, 1);
                assert_eq!(reason, Some("Error".to_string()));
            }
            PodWait::Running(_) => panic!("must not be classified as Running"),
            PodWait::InstallFailed(_) => panic!("must not be classified as an install failure"),
        }
    }

    /// Positive control for the test above: a Terminated init container
    /// with exit code `0` (the expected success case for a feed that
    /// completed before the main container started) must NOT be a
    /// terminal outcome -- the loop must keep polling for the main
    /// container, exactly as before this fix.
    #[test]
    fn classify_pod_wait_keeps_polling_on_a_post_feed_zero_init_exit() {
        let pod: k8s_openapi::api::core::v1::Pod = serde_json::from_value(serde_json::json!({
            "metadata": { "name": "kubeclaw-tool-abc-1" },
            "status": {
                "phase": "Pending",
                "initContainerStatuses": [{
                    "name": "kubeclaw-workspace-init",
                    "image": "kubeclaw-coordinator:e2e",
                    "imageID": "",
                    "ready": false,
                    "restartCount": 0,
                    "started": false,
                    "state": {"terminated": {
                        "exitCode": 0,
                        "startedAt": "2026-09-30T10:00:00Z",
                        "finishedAt": "2026-09-30T10:00:01Z",
                        "reason": "Completed"
                    }}
                }],
                "containerStatuses": [{
                    "name": "tool",
                    "image": "tool-http-get:e2e",
                    "imageID": "",
                    "ready": false,
                    "restartCount": 0,
                    "started": false,
                    "state": {"waiting": {"reason": "PodInitializing"}}
                }]
            }
        }))
        .expect("captured Pod JSON should deserialize");
        assert!(classify_pod_wait(&pod, "kubeclaw-workspace-init")
            .expect("classification must not error")
            .is_none());
    }

    /// Positive control: the ordinary success path (main container
    /// Running, no attachments/init container involved at all) must
    /// still classify as `Running`, unaffected by this fix.
    #[test]
    fn classify_pod_wait_recognizes_the_main_container_running_with_no_init_container_at_all() {
        let pod: k8s_openapi::api::core::v1::Pod = serde_json::from_value(serde_json::json!({
            "metadata": { "name": "kubeclaw-tool-abc-1" },
            "status": {
                "phase": "Running",
                "containerStatuses": [{
                    "name": "tool",
                    "image": "tool-http-get:e2e",
                    "imageID": "docker://sha256:abc",
                    "ready": true,
                    "restartCount": 0,
                    "started": true,
                    "state": {"running": {"startedAt": "2026-09-30T10:00:00Z"}}
                }]
            }
        }))
        .expect("captured Pod JSON should deserialize");
        match classify_pod_wait(&pod, "kubeclaw-workspace-init")
            .expect("classification must not error")
            .expect("a running main container must be a terminal outcome")
        {
            PodWait::Running(name) => assert_eq!(name, "kubeclaw-tool-abc-1"),
            PodWait::InitFailedAfterFeed { .. } => {
                panic!("expected Running, got InitFailedAfterFeed")
            }
            PodWait::InstallFailed(_) => panic!("expected Running, got InstallFailed"),
        }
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
            "10.96.0.53",
            "kubeclaw-coordinator:e2e",
            None,
            false,
            false,
        )
        .expect("valid spec");
        let v = as_json(&job);
        assert_eq!(v["spec"]["activeDeadlineSeconds"], serde_json::json!(30));
    }

    #[test]
    fn two_parallel_calls_to_the_same_tool_in_the_same_turn_get_different_job_names() {
        // Opted-in (`parallel_safe`) calls of one model reply run
        // concurrently — two `http_get` calls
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
            "10.96.0.53",
            "kubeclaw-coordinator:e2e",
            None,
            false,
            false,
        )
        .expect("valid spec");
        let job_b = build_job_spec(
            "kubeclaw",
            "job-bbbbbbbb-2222-2222-2222-222222222222",
            &tool(),
            &invocation(),
            "job-1-token",
            &BTreeMap::new(),
            "10.96.0.53",
            "kubeclaw-coordinator:e2e",
            None,
            false,
            false,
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
            "10.96.0.53",
            "kubeclaw-coordinator:e2e",
            None,
            false,
            false,
        )
        .expect("valid spec");
        let job_b = build_job_spec(
            "kubeclaw",
            "job-bbbbbbbb-2222-2222-2222-222222222222",
            &long_named_tool,
            &invocation(),
            "job-1-token",
            &BTreeMap::new(),
            "10.96.0.53",
            "kubeclaw-coordinator:e2e",
            None,
            false,
            false,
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

/// The Job JSON of a sandbox row, and the readiness cache. The runner-level behaviour (no Secret for `none`, profile
/// resolution by `egress_name`) is in `background_tests`, which owns the mock apiserver.
/// `sandbox_row` and the sandbox spec helpers are borrowed by the sibling test modules in `volumes.rs` and `warm.rs`.
#[cfg(test)]
pub(super) mod sandbox_tests {
    use super::*;
    use crate::jobs::{SandboxJob, SandboxNetwork, ToolInvocation, ToolManifestRow};
    use super::background_tests::global_log;
    use serde_json::{json, Value};

    pub(in crate::jobs::k8s) fn sandbox_row(network: SandboxNetwork, runtime_class: Option<&str>) -> ToolManifestRow {
        ToolManifestRow {
            name: "sandbox-box".to_string(),
            image: "example.com/x@sha256:1111111111111111111111111111111111111111111111111111111111111111".to_string(),
            description: "d".to_string(),
            args_json_schema: json!({}),
            credentials: vec![],
            resources: json!({}),
            timeout_seconds: 30,
            needs_workspace: false,
            uses: Default::default(),
            identity_claims: None,
            background_deadline_seconds: None,
            background_reporting: false,
            user_services: false,
            requires_approval: false,
            parallel_safe: false,
            scratch_mib: None,
            run_as: None,
            shm_mib: None,
            exec: Some(json!({"argv": ["/bin/true"]})),
            sandbox: Some(SandboxJob {
                name: "box".into(),
                network,
                egress_name: "sandbox:box".into(),
                runtime_class: runtime_class.map(str::to_string),
                work_mib: 128,
            }),
            volumes: Vec::new(),
            network: None,
        }
    }

    fn inv() -> ToolInvocation {
        ToolInvocation {
            exec_spec: None,
            mounts: Vec::new(),
            job_id: None,
            tool: "sandbox-box".into(),
            arguments: json!({}),
            turn_id: "turn-1".into(),
            workspace: "/workspace/turn-1".into(),
            scope: kubeclaw_broker::ScopeClaim::Unscoped,
            egress_admitted: None,
        }
    }

    fn job(t: &ToolManifestRow, proxy: Option<&str>, deleg: bool, egress: Option<&crate::egress::Profile>) -> Value {
        let j = build_job_spec_with(
            "ns",
            "job-1",
            t,
            &inv(),
            "kubeclaw-tool-token-job-1",
            &BTreeMap::new(),
            "10.96.0.53",
            "kubeclaw-coordinator:e2e",
            WorkspaceSizing::None,
            deleg,
            deleg,
            None,
            crate::config::DEFAULT_TOOL_SCRATCH_MAX_MIB,
            crate::config::DEFAULT_TOOL_SHM_MAX_MIB,
            proxy,
            egress.into(),
        )
        .unwrap();
        serde_json::to_value(j).unwrap()
    }

    fn pod(v: &Value) -> &Value {
        &v["spec"]["template"]["spec"]
    }
    fn labels(v: &Value) -> &Value {
        &v["spec"]["template"]["metadata"]["labels"]
    }

    #[test]
    fn tool_and_sandbox_pod_templates_carry_the_job_id_annotation_and_no_job_id_label() {
        let id = uuid::Uuid::from_u128(0xabc);
        let mut with_id = inv();
        with_id.job_id = Some(id);
        let build = |t: &ToolManifestRow, i: &ToolInvocation| {
            let j = build_job_spec_with(
                "ns", "job-1", t, i, "tok", &BTreeMap::new(), "10.96.0.53", "img", WorkspaceSizing::None, false, false, None,
                crate::config::DEFAULT_TOOL_SCRATCH_MAX_MIB, crate::config::DEFAULT_TOOL_SHM_MAX_MIB, None, EgressChoice::None,
            )
            .unwrap();
            serde_json::to_value(j).unwrap()
        };
        let annotation = |v: &Value| v["spec"]["template"]["metadata"]["annotations"]["kubeclaw.io/job-id"].clone();
        for n in [SandboxNetwork::None, SandboxNetwork::Broker, SandboxNetwork::Profile] {
            let v = build(&sandbox_row(n, None), &with_id);
            assert_eq!(annotation(&v), json!(id.to_string()), "{n:?}");
            assert!(labels(&v).get("kubeclaw.io/job-id").is_none(), "no job-id label: {}", labels(&v));
            assert!(v["metadata"].get("annotations").is_none());
        }
        // Without an id (a call that never registered) the annotation is omitted.
        let v = build(&sandbox_row(SandboxNetwork::Broker, None), &inv());
        assert!(v["spec"]["template"]["metadata"].get("annotations").is_none());
    }

    #[test]
    fn labels_per_network_mode() {
        for (n, mode, workload) in [
            (SandboxNetwork::None, "none", false),
            (SandboxNetwork::Broker, "broker", true),
            (SandboxNetwork::Profile, "profile", true),
        ] {
            let v = job(&sandbox_row(n, None), None, false, None);
            let l = labels(&v);
            assert_eq!(l["kubeclaw.io/source"], "sandbox");
            assert_eq!(l["kubeclaw.io/sandbox"], mode);
            assert_eq!(l["kubeclaw.io/tool"], "sandbox-box");
            assert_eq!(l["kubeclaw.io/tier"], "t3");
            assert_eq!(l.get("kubeclaw.io/workload").is_some(), workload, "{mode}: {l}");
            assert!(v["metadata"]["name"].as_str().unwrap().starts_with("kubeclaw-tool-sandbox-box-"), "{v}");
        }
    }

    #[test]
    fn a_none_sandbox_has_no_token_volume_mount_env_or_secret_reference() {
        // Even a caller that says delegation, identity and a proxy are wanted gets none of them.
        let v = job(&sandbox_row(SandboxNetwork::None, None), Some("broker:3128"), true, None);
        let s = v.to_string();
        assert!(!s.contains("kubeclaw-tool-token") && !s.contains("secretKeyRef") && !s.contains("\"secret\""), "{s}");
        assert!(!s.contains("KUBECLAW_PROXY") && !s.contains("HTTPS_PROXY") && !s.contains("DELEGATION"), "{s}");
        let names: Vec<&str> = pod(&v)["volumes"].as_array().unwrap().iter().map(|e| e["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["scratch", "kubeclaw-exec", "work"]);
        let mounts: Vec<&str> = pod(&v)["containers"][0]["volumeMounts"].as_array().unwrap().iter().map(|e| e["name"].as_str().unwrap()).collect();
        assert_eq!(mounts, ["scratch", "kubeclaw-exec", "work"]);
    }

    #[test]
    fn a_broker_sandbox_has_the_token_and_the_proxy_env_only_with_a_connect_credential() {
        let t = sandbox_row(SandboxNetwork::Broker, None);
        let with = job(&t, Some("broker:3128"), false, None);
        assert_eq!(pod(&with)["volumes"][0]["name"], "token");
        assert_eq!(pod(&with)["volumes"][0]["secret"]["secretName"], "kubeclaw-tool-token-job-1");
        let env = pod(&with)["containers"][0]["env"].as_array().unwrap().clone();
        assert!(env.iter().any(|e| e["name"] == "KUBECLAW_PROXY_TOKEN"));
        let without = job(&t, None, false, None);
        assert_eq!(pod(&without)["volumes"][0]["name"], "token", "the token mount is there either way");
        assert!(!without.to_string().contains("KUBECLAW_PROXY_TOKEN"));
    }

    #[test]
    fn runtime_class_work_volume_and_home() {
        let v = job(&sandbox_row(SandboxNetwork::None, Some("gvisor")), None, false, None);
        assert_eq!(pod(&v)["runtimeClassName"], "gvisor");
        let vols = pod(&v)["volumes"].as_array().unwrap();
        let work = vols.iter().find(|e| e["name"] == "work").unwrap();
        assert_eq!(work, &json!({"name": "work", "emptyDir": {"sizeLimit": "128Mi"}}), "disk-backed: no medium");
        let c = &pod(&v)["containers"][0];
        let m = c["volumeMounts"].as_array().unwrap().iter().find(|e| e["name"] == "work").unwrap().clone();
        assert_eq!(m, json!({"name": "work", "mountPath": "/work"}), "read-write");
        assert!(c["volumeMounts"].as_array().unwrap().iter().any(|e| e["name"] == "scratch" && e["mountPath"] == "/tmp"));
        let env = c["env"].as_array().unwrap();
        let homes: Vec<&Value> = env.iter().filter(|e| e["name"] == "HOME").collect();
        assert_eq!(homes.len(), 1, "one HOME: {env:?}");
        assert_eq!(homes[0]["value"], "/work");
        assert_eq!(env.last().unwrap()["name"], "HOME", "last, so it wins");
        assert!(env.iter().any(|e| e["name"] == "TMPDIR" && e["value"] == "/tmp"));
        // Without a runtime class the key is absent; the hardened context is unchanged.
        let plain = job(&sandbox_row(SandboxNetwork::None, None), None, false, None);
        assert!(pod(&plain).get("runtimeClassName").is_none());
        assert_eq!(pod(&plain)["enableServiceLinks"], false, "a sandbox pod sees no *_SERVICE_HOST envs");
        assert_eq!(pod(&plain)["containers"][0]["securityContext"], json!({"readOnlyRootFilesystem": true, "allowPrivilegeEscalation": false, "capabilities": {"drop": ["ALL"]}}));
        assert_eq!(pod(&plain)["securityContext"]["runAsUser"], 65532);
    }

    /// A none sandbox Job is the equivalent exec Job plus exactly the documented changes.
    #[test]
    fn a_none_sandbox_job_differs_from_the_equivalent_exec_job_only_by_the_documented_changes() {
        let mut exec_row = sandbox_row(SandboxNetwork::None, None);
        exec_row.sandbox = None;
        let mut expected = job(&exec_row, None, false, None);
        // Documented changes: pod labels, no token volume/mount, /work volume + mount, HOME=/work.
        let l = expected["spec"]["template"]["metadata"]["labels"].as_object_mut().unwrap();
        l.remove("kubeclaw.io/workload");
        l.insert("kubeclaw.io/source".into(), json!("sandbox"));
        l.insert("kubeclaw.io/sandbox".into(), json!("none"));
        // The Job's own labels follow its template (source stays `foreground`).
        let mut job_labels = expected["spec"]["template"]["metadata"]["labels"].clone();
        job_labels["kubeclaw.io/source"] = json!("foreground");
        expected["metadata"]["labels"] = job_labels;
        let p = &mut expected["spec"]["template"]["spec"];
        p["enableServiceLinks"] = json!(false);
        let vols = p["volumes"].as_array_mut().unwrap();
        vols.retain(|e| e["name"] != "token");
        vols.push(json!({"name": "work", "emptyDir": {"sizeLimit": "128Mi"}}));
        let c = &mut p["containers"][0];
        let mounts = c["volumeMounts"].as_array_mut().unwrap();
        mounts.retain(|e| e["name"] != "token");
        mounts.push(json!({"name": "work", "mountPath": "/work"}));
        let env = c["env"].as_array_mut().unwrap();
        env.retain(|e| e["name"] != "HOME");
        env.push(json!({"name": "HOME", "value": "/work"}));
        // The row name is the same in both, so the job name is too.
        assert_eq!(job(&sandbox_row(SandboxNetwork::None, None), None, false, None), expected);
    }

    fn a_profile() -> crate::egress::Profile {
        serde_json::from_value(json!({"name": "scan", "tools": [{"name": "x", "image": "i"}], "dns": "cluster", "ping": true, "capabilities": ["NET_RAW"]})).unwrap()
    }

    #[test]
    fn only_a_profile_sandbox_takes_a_profile_and_the_key_is_the_egress_name() {
        let p = a_profile();
        let prof = job(&sandbox_row(SandboxNetwork::Profile, None), None, false, Some(&p));
        assert_eq!(labels(&prof)["kubeclaw.io/egress-profile"], "scan");
        assert_eq!(pod(&prof)["dnsPolicy"], "ClusterFirst");
        assert_eq!(pod(&prof)["volumes"][0]["name"], "token", "a profile sandbox keeps the token");
        assert_eq!(labels(&prof)["kubeclaw.io/workload"], "true");
        for n in [SandboxNetwork::None, SandboxNetwork::Broker] {
            let v = job(&sandbox_row(n, None), None, false, Some(&p));
            assert!(labels(&v).get("kubeclaw.io/egress-profile").is_none(), "{n:?}");
            assert_eq!(pod(&v)["dnsPolicy"], "None", "{n:?}");
        }
        // A registry tool still resolves by its own name.
        let mut tool = sandbox_row(SandboxNetwork::None, None);
        tool.sandbox = None;
        assert_eq!(egress_key(&tool), Some("sandbox-box"));
        assert_eq!(egress_key(&sandbox_row(SandboxNetwork::Profile, None)), Some("sandbox:box"));
        assert_eq!(egress_key(&sandbox_row(SandboxNetwork::Broker, None)), None);
        assert_eq!(egress_key(&sandbox_row(SandboxNetwork::None, None)), None);
    }

    /// A sandbox Job's labels are the template's too, with `source` foreground (not the template's `sandbox`), so a Job selector by
    /// tool or by `source=foreground` still finds it. A `none` sandbox keeps its template without `workload`.
    #[test]
    fn sandbox_job_labels_follow_the_template_with_the_job_source() {
        for n in [SandboxNetwork::None, SandboxNetwork::Broker, SandboxNetwork::Profile] {
            let v = job(&sandbox_row(n, None), None, false, None);
            assert_eq!(labels(&v)["kubeclaw.io/source"], "sandbox", "{n:?}");
            let mut want = labels(&v).clone();
            want["kubeclaw.io/source"] = json!("foreground");
            assert_eq!(v["metadata"]["labels"], want, "{n:?}");
            assert_eq!(v["metadata"]["labels"]["kubeclaw.io/tool"], "sandbox-box", "{n:?}");
        }
    }

    #[test]
    fn work_mib_is_clamped_to_the_operator_scratch_ceiling() {
        let mut t = sandbox_row(SandboxNetwork::None, None);
        t.sandbox.as_mut().unwrap().work_mib = 100_000;
        let limit = |t: &ToolManifestRow, ceiling: u32| {
            let j = build_job_spec_with(
                "ns", "job-1", t, &inv(), "tok", &BTreeMap::new(), "10.96.0.53", "img", WorkspaceSizing::None, false, false, None,
                ceiling, crate::config::DEFAULT_TOOL_SHM_MAX_MIB, None, EgressChoice::None,
            )
            .unwrap();
            let v = serde_json::to_value(j).unwrap();
            pod(&v)["volumes"].as_array().unwrap().iter().find(|e| e["name"] == "work").unwrap()["emptyDir"]["sizeLimit"].clone()
        };
        assert_eq!(limit(&t, 2048), "2048Mi", "above the ceiling yields the ceiling");
        assert_eq!(limit(&t, crate::config::DEFAULT_TOOL_SCRATCH_MAX_MIB), format!("{}Mi", crate::config::DEFAULT_TOOL_SCRATCH_MAX_MIB));
        t.sandbox.as_mut().unwrap().work_mib = 64;
        assert_eq!(limit(&t, 2048), "64Mi", "below the ceiling is kept");
        t.sandbox.as_mut().unwrap().work_mib = u32::MAX;
        assert_eq!(limit(&t, 2048), "2048Mi", "a huge value (beyond i32) is clamped, not defaulted");
    }

    #[test]
    fn a_tool_named_like_a_sandbox_gets_no_sandbox_labels() {
        let mut t = sandbox_row(SandboxNetwork::None, None);
        t.sandbox = None;
        let v = job(&t, None, false, None);
        assert!(labels(&v).get("kubeclaw.io/source").is_none() && labels(&v).get("kubeclaw.io/sandbox").is_none());
        assert_eq!(labels(&v)["kubeclaw.io/workload"], "true");
        assert!(pod(&v).get("runtimeClassName").is_none());
        assert!(pod(&v).get("enableServiceLinks").is_none(), "wrapper/template specs are unchanged");
        assert!(!pod(&v)["volumes"].to_string().contains("\"work\""));
    }

    // ----- ReadyCache -----

    #[tokio::test]
    async fn the_ready_cache_keeps_positives_thirty_seconds_and_negatives_five() {
        for (answer, ttl) in [(true, 30), (false, 5)] {
            let c = ReadyCache::default();
            let calls = std::sync::atomic::AtomicUsize::new(0);
            let t0 = std::time::Instant::now();
            let chk = || async {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok::<bool, String>(answer)
            };
            assert_eq!(c.get(t0, || t0, chk).await, answer);
            assert_eq!(c.get(t0 + Duration::from_secs(ttl - 1), || t0, chk).await, answer);
            assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1, "answer={answer}: cached");
            assert_eq!(c.get(t0 + Duration::from_secs(ttl), || t0, chk).await, answer);
            assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2, "answer={answer}: refreshed at {ttl} s");
        }
    }

    #[tokio::test]
    async fn the_ready_cache_turns_an_error_into_not_ready_cached_five_seconds_and_recovers() {
        let c = ReadyCache::default();
        let t0 = std::time::Instant::now();
        assert!(!c.get(t0, || t0, || async { Err::<bool, _>("boom".to_string()) }).await);
        // Within the negative TTL the (now true) check is not even asked.
        assert!(!c.get(t0 + Duration::from_secs(4), || t0, || async { Ok::<_, String>(true) }).await);
        assert!(c.get(t0 + Duration::from_secs(5), || t0 + Duration::from_secs(5), || async { Ok::<_, String>(true) }).await, "recovers after 5 s");
        // A positive then survives until 30 s after ITS check.
        assert!(c.get(t0 + Duration::from_secs(34), || t0 + Duration::from_secs(34), || async { Ok::<_, String>(false) }).await);
        assert!(!c.get(t0 + Duration::from_secs(35), || t0, || async { Ok::<_, String>(false) }).await);
    }

    #[tokio::test]
    async fn the_ready_cache_tells_a_missing_policy_from_a_failed_check() {
        use crate::jobs::NetworkState;
        let now = std::time::Instant::now();
        let c = ReadyCache::default();
        assert_eq!(c.get_state(now, || now, || async { Ok::<_, String>(false) }).await, NetworkState::Missing);
        let c = ReadyCache::default();
        assert_eq!(c.get_state(now, || now, || async { Err::<bool, _>("boom".to_string()) }).await, NetworkState::Unknown);
        let c = ReadyCache::default();
        assert_eq!(c.get_state(now, || now, || async { Ok::<_, String>(true) }).await, NetworkState::Ready);
    }

    #[tokio::test]
    async fn a_missing_policy_is_logged_at_error() {
        let log = global_log();
        let c = ReadyCache::default();
        let now = std::time::Instant::now();
        assert!(!c.get(now, || now, || async { Ok::<_, String>(false) }).await);
        let text = String::from_utf8_lossy(&log.0.lock().unwrap()).to_string();
        assert!(text.contains("ERROR") && text.contains("sandbox network policy is missing"), "{text}");
        // A failed check logs the (unique) cause at ERROR as well.
        let marker = format!("probe-{}", uuid::Uuid::new_v4());
        let c = ReadyCache::default();
        assert!(!c.get(now, || now, || async { Err::<bool, _>(marker.clone()) }).await);
        let text = String::from_utf8_lossy(&log.0.lock().unwrap()).to_string();
        assert!(
            text.lines().any(|l| l.contains("ERROR") && l.contains(&marker) && l.contains("could not check the sandbox network policy")),
            "{text}"
        );
    }

    #[tokio::test]
    async fn the_ready_cache_stamps_the_entry_after_the_check_so_a_slow_negative_is_not_born_expired() {
        let c = ReadyCache::default();
        let t0 = std::time::Instant::now();
        // The check "took" 5 s (the get timeout): the entry is stamped at its end, t0 + 5.
        let done = t0 + SANDBOX_GET_TIMEOUT;
        assert!(!c.get(t0, || done, || async { Err::<bool, _>("timed out".to_string()) }).await);
        // 1 s after the check finished the negative is still served (stamped at `t0`, it would have expired already).
        assert!(!c.get(done + Duration::from_secs(1), || done, || async { Ok::<_, String>(true) }).await);
        assert!(c.get(done + SANDBOX_NOT_READY_TTL, || done + SANDBOX_NOT_READY_TTL, || async { Ok::<_, String>(true) }).await);
    }

    fn gateway_none_row() -> ToolManifestRow {
        let mut t = sandbox_row(SandboxNetwork::None, None);
        t.uses.attachments = true;
        t.credentials = vec!["web".into()];
        t
    }

    #[test]
    fn a_none_row_gets_no_gateway_or_service_envs_even_if_the_caller_resolved_some() {
        let envs: BTreeMap<String, String> = [("KUBECLAW_GATEWAY_URL", "http://gw"), ("WEB_BASE_URL", "http://x")]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let t = gateway_none_row();
        let j = build_job_spec_with("ns", "job-1", &t, &inv(), "tok", &envs, "10.96.0.53", "img", WorkspaceSizing::None, true, true, None, 256, 64, Some("b:1"), EgressChoice::None).unwrap();
        let s = serde_json::to_string(&j).unwrap();
        assert!(!s.contains("KUBECLAW_") && !s.contains("WEB_BASE_URL"), "{s}");
        // A broker row keeps them.
        let mut b = t.clone();
        b.sandbox.as_mut().unwrap().network = SandboxNetwork::Broker;
        let j = build_job_spec_with("ns", "job-1", &b, &inv(), "tok", &envs, "10.96.0.53", "img", WorkspaceSizing::None, false, false, None, 256, 64, None, EgressChoice::None).unwrap();
        assert!(serde_json::to_string(&j).unwrap().contains("KUBECLAW_GATEWAY_URL"));
    }

    #[test]
    fn check_sandbox_row_refuses_what_a_sandbox_may_not_carry() {
        use crate::jobs::{check_sandbox_row, ServiceGrant};
        let none = ServiceGrant::default();
        assert!(check_sandbox_row(&sandbox_row(SandboxNetwork::None, None), &none).is_ok());
        let mut plain = sandbox_row(SandboxNetwork::None, None);
        plain.sandbox = None;
        plain.exec = None;
        plain.needs_workspace = true;
        assert!(check_sandbox_row(&plain, &none).is_ok(), "a non-sandbox row is not this check's business");
        assert!(check_sandbox_row(&gateway_none_row(), &none).unwrap_err().to_string().contains("credentials"));
        let mut t = sandbox_row(SandboxNetwork::None, None);
        t.uses.attachments = true;
        assert!(check_sandbox_row(&t, &none).unwrap_err().to_string().contains("uses"));
        let mut t = sandbox_row(SandboxNetwork::None, None);
        t.background_reporting = true;
        assert!(check_sandbox_row(&t, &none).is_err());
        let mut t = sandbox_row(SandboxNetwork::None, None);
        t.user_services = true;
        assert!(check_sandbox_row(&t, &none).is_err());
        let mut grant = ServiceGrant::default();
        grant.envs.insert("SVC_URL".into(), "http://s".into());
        assert!(check_sandbox_row(&sandbox_row(SandboxNetwork::None, None), &grant).unwrap_err().to_string().contains("services"));
        // A broker sandbox may carry credentials and uses.
        let mut b = gateway_none_row();
        b.sandbox.as_mut().unwrap().network = SandboxNetwork::Broker;
        assert!(check_sandbox_row(&b, &none).is_ok());
        // The row and egress names must follow from the sandbox name; the work volume is at least 1 MiB.
        let mut t = sandbox_row(SandboxNetwork::None, None);
        t.name = "other".into();
        assert!(check_sandbox_row(&t, &none).unwrap_err().to_string().contains("sandbox-box"));
        let mut t = sandbox_row(SandboxNetwork::Profile, None);
        t.sandbox.as_mut().unwrap().egress_name = "sandbox-box".into();
        assert!(check_sandbox_row(&t, &none).unwrap_err().to_string().contains("egress name"));
        let mut t = sandbox_row(SandboxNetwork::None, None);
        t.sandbox.as_mut().unwrap().work_mib = 0;
        assert!(check_sandbox_row(&t, &none).unwrap_err().to_string().contains("work volume"));
        t.sandbox.as_mut().unwrap().work_mib = 1;
        assert!(check_sandbox_row(&t, &none).is_ok());
        // Every network: no exec marker, or a workspace.
        for n in [SandboxNetwork::None, SandboxNetwork::Broker, SandboxNetwork::Profile] {
            let mut t = sandbox_row(n, None);
            t.exec = None;
            assert!(check_sandbox_row(&t, &none).unwrap_err().to_string().contains("exec"), "{n:?}");
            assert!(stdin_document(&t, &inv()).is_err(), "{n:?}: never fed the plain invocation");
            let mut t = sandbox_row(n, None);
            t.needs_workspace = true;
            assert!(check_sandbox_row(&t, &none).unwrap_err().to_string().contains("workspace"), "{n:?}");
        }
    }

    #[tokio::test]
    async fn the_fake_runner_refuses_malformed_sandbox_rows_too() {
        use crate::jobs::{FakeJobRunner, JobRunner};
        let f = FakeJobRunner::new([("sandbox-box".to_string(), JobResult::Ok(json!({})))].into_iter().collect());
        let who = kubeclaw_store::PrincipalId(uuid::Uuid::new_v4());
        let mut t = sandbox_row(SandboxNetwork::None, None);
        t.exec = None;
        assert!(f.run(&t, &inv(), &who, &[], None, None).await.is_err());
        assert!(f.run(&gateway_none_row(), &inv(), &who, &[], None, None).await.is_err());
        let ok = sandbox_row(SandboxNetwork::None, None);
        let mut i = inv();
        i.exec_spec = Some(json!({"v": 1}));
        assert!(f.run(&ok, &i, &who, &[], None, None).await.is_ok());
        // The fake's own second lock: a none row is refused while not ready; a broker row is not.
        f.set_sandbox_network_ready(false);
        assert!(f.run(&ok, &i, &who, &[], None, None).await.is_err());
        assert!(f.run(&sandbox_row(SandboxNetwork::Broker, None), &i, &who, &[], None, None).await.is_ok());
    }

    #[tokio::test]
    async fn fake_and_disabled_runners_answer_per_the_spec() {
        use crate::jobs::{DisabledJobRunner, FakeJobRunner, JobRunner};
        let f = FakeJobRunner::new(Default::default());
        assert!(f.sandbox_network_ready().await, "the fake defaults to ready");
        f.set_sandbox_network_ready(false);
        assert!(!f.sandbox_network_ready().await);
        f.set_sandbox_network_ready(true);
        assert!(f.sandbox_network_ready().await);
        assert!(!DisabledJobRunner.sandbox_network_ready().await, "fail closed");
    }
}
