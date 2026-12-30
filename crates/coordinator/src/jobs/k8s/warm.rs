//! Warm sandbox pods: create timeout, forbidden detection, the exec line wire form and the warm runner paths.

use super::*;
#[cfg(test)]
use super::background::background_tests;
#[cfg(test)]
use super::spec::sandbox_tests;

pub(super) const WARM_CREATE_TIMEOUT: Duration = Duration::from_secs(10);

/// True when `e` (from `warm_start`) is the API server refusing the pod create with 403: the `warm-sandboxes`
/// component is not installed. The turn layer maps it to "warm sandboxes are not enabled on this install".
pub fn warm_forbidden(e: &anyhow::Error) -> bool {
    e.chain().any(|c| matches!(c.downcast_ref::<kube::Error>(), Some(kube::Error::Api(a)) if a.code == 403))
}

/// The wire form of a v1 spec for `kubeclaw-exec line`: exactly one line. A trailing newline is normalised;
/// a newline inside is refused (compact serde_json never emits one: it escapes `\n` in strings).
pub(crate) fn warm_exec_line(spec: &[u8]) -> anyhow::Result<Vec<u8>> {
    let body = spec.strip_suffix(b"\n").unwrap_or(spec);
    if body.contains(&b'\n') {
        anyhow::bail!("the exec spec must be one compact JSON line");
    }
    let mut v = body.to_vec();
    v.push(b'\n');
    Ok(v)
}

/// Reads `r` to EOF, failing with `OutputTooLarge` as soon as more than `cap` bytes arrived (the rest is never buffered).
pub(crate) async fn read_capped<R: tokio::io::AsyncRead + Unpin>(mut r: R, cap: usize) -> Result<Vec<u8>, crate::jobs::WarmExecError> {
    use tokio::io::AsyncReadExt;
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = r
            .read(&mut buf)
            .await
            .map_err(|e| crate::jobs::WarmExecError::Connection(anyhow::Error::new(e).context("reading exec stdout")))?;
        if n == 0 {
            return Ok(out);
        }
        if out.len() + n > cap {
            return Err(crate::jobs::WarmExecError::OutputTooLarge);
        }
        out.extend_from_slice(&buf[..n]);
    }
}

/// A listed pod as a `WarmPod`.
pub(super) fn warm_pod_of(p: &Pod) -> crate::jobs::WarmPod {
    use crate::jobs::WarmPhase;
    let phase = match p.status.as_ref().and_then(|s| s.phase.as_deref()) {
        Some("Pending") => WarmPhase::Pending,
        Some("Running") => WarmPhase::Running,
        Some("Succeeded") => WarmPhase::Succeeded,
        Some("Failed") => WarmPhase::Failed,
        _ => WarmPhase::Unknown,
    };
    crate::jobs::WarmPod {
        name: p.metadata.name.clone().unwrap_or_default(),
        warm_id: p
            .metadata
            .labels
            .as_ref()
            .and_then(|l| l.get("kubeclaw.io/warm-id"))
            .and_then(|v| uuid::Uuid::parse_str(v).ok()),
        created: p.metadata.creation_timestamp.as_ref().map_or_else(chrono::Utc::now, |t| t.0),
        phase,
        deleting: p.metadata.deletion_timestamp.is_some(),
    }
}

#[cfg(test)]
mod warm_tests {
    use super::sandbox_tests::sandbox_row;
    use super::*;
    use crate::jobs::{SandboxNetwork, WarmPodSpec, WorkSource};
    use serde_json::{json, Value};

    fn spec(network: SandboxNetwork) -> WarmPodSpec {
        WarmPodSpec {
            pod_name: "kc-warm-1".into(),
            warm_id: uuid::Uuid::from_u128(7),
            tool: sandbox_row(network, Some("gvisor")),
            lifetime: Duration::from_secs(3600),
            work: WorkSource::EmptyDir,
            mounts: Vec::new(),
            // unscoped: warm pod spec fixture
            scope: kubeclaw_broker::ScopeClaim::Unscoped,
        }
    }

    fn mount(path: &str, read_only: bool, id: Option<u128>) -> crate::jobs::VolumeMount {
        let volume_id = id.map(uuid::Uuid::from_u128);
        crate::jobs::VolumeMount {
            claim: volume_id.map_or_else(|| "operator-claim".to_string(), crate::jobs::volume_pvc_name),
            path: path.into(),
            read_only,
            volume_id,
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
        }
    }

    fn per_call_job(t: &ToolManifestRow) -> Value {
        let j = build_job_spec_with(
            "ns",
            "job-1",
            t,
            &inv(),
            "tok",
            &BTreeMap::new(),
            "10.96.0.53",
            "img:init",
            WorkspaceSizing::None,
            false,
            false,
            None,
            crate::config::DEFAULT_TOOL_SCRATCH_MAX_MIB,
            crate::config::DEFAULT_TOOL_SHM_MAX_MIB,
            None,
            EgressChoice::None,
        )
        .unwrap();
        serde_json::to_value(j).unwrap()
    }

    fn warm_pod(s: &WarmPodSpec) -> Value {
        let p = build_warm_pod(
            "ns",
            s,
            "10.96.0.53",
            "img:init",
            crate::config::DEFAULT_TOOL_SCRATCH_MAX_MIB,
            crate::config::DEFAULT_TOOL_SHM_MAX_MIB,
            EgressChoice::None,
        )
        .unwrap();
        serde_json::to_value(p).unwrap()
    }

    /// `/work` is mounted exactly once, from the volume named `work`, and the root filesystem stays read-only.
    fn assert_one_work_mount(pod: &Value) {
        let c = &pod["spec"]["containers"][0];
        let work: Vec<&Value> = c["volumeMounts"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["mountPath"] == "/work")
            .collect();
        assert_eq!(work.len(), 1, "{work:?}");
        assert_eq!(work[0]["name"], "work");
        assert_eq!(c["securityContext"]["readOnlyRootFilesystem"], true);
    }

    #[test]
    fn a_warm_pod_with_a_work_mount_replaces_the_empty_dir_and_labels_the_volume_ids() {
        let mut s = spec(SandboxNetwork::None);
        s.work = WorkSource::Pvc;
        s.mounts = vec![mount("/work", false, Some(0xab)), mount("/data", false, Some(0xcd))];
        let pod = warm_pod(&s);
        let vols = pod["spec"]["volumes"].as_array().unwrap();
        let work = vols.iter().find(|v| v["name"] == "work").unwrap();
        assert_eq!(work["persistentVolumeClaim"]["claimName"], crate::jobs::volume_pvc_name(uuid::Uuid::from_u128(0xab)));
        assert!(work.get("emptyDir").is_none());
        assert_eq!(vols.iter().filter(|v| v["name"] == "work").count(), 1);
        assert_one_work_mount(&pod);
        let l = &pod["metadata"]["labels"];
        assert_eq!(l["kubeclaw.io/volumes"], "true");
        assert_eq!(l["kubeclaw.io/volume-id-0"], uuid::Uuid::from_u128(0xab).to_string());
        assert_eq!(l["kubeclaw.io/volume-id-1"], uuid::Uuid::from_u128(0xcd).to_string());
        assert_eq!(pod["spec"]["securityContext"]["fsGroupChangePolicy"], "OnRootMismatch");
        assert!(pod["spec"]["securityContext"]["fsGroup"].is_number());
    }

    #[test]
    fn a_deployment_mount_on_a_warm_pod_is_read_only_and_unlabelled() {
        let mut s = spec(SandboxNetwork::None);
        s.mounts = vec![mount("/ref", true, None)];
        let pod = warm_pod(&s);
        let vols = pod["spec"]["volumes"].as_array().unwrap();
        let v = vols.iter().find(|v| v["name"] == "vol-0").unwrap();
        assert_eq!(v["persistentVolumeClaim"], json!({"claimName": "operator-claim", "readOnly": true}));
        let work = vols.iter().find(|v| v["name"] == "work").unwrap();
        assert!(work.get("emptyDir").is_some(), "/work stays the emptyDir");
        assert_one_work_mount(&pod);
        let labels = pod["metadata"]["labels"].as_object().unwrap();
        assert!(labels.keys().all(|k| !k.starts_with("kubeclaw.io/volume")), "{labels:?}");
    }

    #[test]
    fn a_warm_pod_without_mounts_is_byte_identical_to_before() {
        let s = spec(SandboxNetwork::None);
        let pod = warm_pod(&s).to_string();
        assert!(!pod.contains("persistentVolumeClaim") && !pod.contains("fsGroupChangePolicy") && !pod.contains("kubeclaw.io/volume"));
    }

    #[test]
    fn work_source_pvc_requires_a_work_mount_and_the_reverse() {
        let build = |s: &WarmPodSpec| build_warm_pod("ns", s, "d", "i", 256, 64, EgressChoice::None);
        let mut s = spec(SandboxNetwork::None);
        s.work = WorkSource::Pvc;
        assert!(build(&s).is_err(), "Pvc without a /work mount");
        let mut s = spec(SandboxNetwork::None);
        s.mounts = vec![mount("/work", false, Some(1))];
        assert!(build(&s).is_err(), "a /work mount with an emptyDir source");
        s.work = WorkSource::Pvc;
        assert!(build(&s).is_ok());
    }

    fn drop_token(pod_spec: &mut Value) {
        let vols = pod_spec["volumes"].as_array_mut().unwrap();
        vols.retain(|v| v["name"] != "token");
        let mounts = pod_spec["containers"][0]["volumeMounts"].as_array_mut().unwrap();
        mounts.retain(|m| m["name"] != "token");
    }

    /// Goldens: the per-call Job of each sandbox mode, captured from `build_job_spec_with` BEFORE the shared builder
    /// refactor, with the arguments of `per_call_job`. They catch drift the shared builder could otherwise
    /// introduce unseen. Update them only for a deliberate change to the per-call Job.
    #[test]
    fn the_per_call_jobs_are_byte_for_byte_the_pre_refactor_output() {
        for (network, golden) in [
            (SandboxNetwork::None, include_str!("../testdata/per_call_job_none.json")),
            (SandboxNetwork::Broker, include_str!("../testdata/per_call_job_broker.json")),
            (SandboxNetwork::Profile, include_str!("../testdata/per_call_job_profile.json")),
        ] {
            let golden: Value = serde_json::from_str(golden).unwrap();
            assert_eq!(per_call_job(&spec(network).tool), golden, "{network:?}");
        }
    }

    #[test]
    fn the_warm_pod_is_the_per_call_sandbox_template_except_the_documented_differences() {
        for network in [SandboxNetwork::None, SandboxNetwork::Broker, SandboxNetwork::Profile] {
            let s = spec(network);
            let job = per_call_job(&s.tool);
            let pod = warm_pod(&s);
            assert_eq!(pod["kind"], "Pod");
            assert_eq!(pod["apiVersion"], "v1");
            assert!(pod["metadata"].get("ownerReferences").is_none(), "ownerless");
            assert_eq!(pod["metadata"]["name"], "kc-warm-1");

            // Expected = the per-call template with exactly the documented differences applied.
            let mut expect_spec = job["spec"]["template"]["spec"].clone();
            if network != SandboxNetwork::None {
                drop_token(&mut expect_spec);
            }
            expect_spec["containers"][0]["command"] = json!(["/.kubeclaw/exec", "serve"]);
            let c = expect_spec["containers"][0].as_object_mut().unwrap();
            for k in ["stdin", "stdinOnce", "tty"] {
                c.remove(k);
            }
            expect_spec["activeDeadlineSeconds"] = json!(3600);
            assert_eq!(pod["spec"], expect_spec, "{network:?}");

            let mut expect_labels = job["spec"]["template"]["metadata"]["labels"].clone();
            expect_labels["kubeclaw.io/warm"] = json!("true");
            expect_labels["kubeclaw.io/warm-id"] = json!(uuid::Uuid::from_u128(7).to_string());
            assert_eq!(pod["metadata"]["labels"], expect_labels, "{network:?}");
        }
    }

    #[test]
    fn labels_deadline_command_and_restrictions_of_the_warm_pod() {
        for network in [SandboxNetwork::None, SandboxNetwork::Broker, SandboxNetwork::Profile] {
            let pod = warm_pod(&spec(network));
            let l = &pod["metadata"]["labels"];
            assert_eq!(l["kubeclaw.io/source"], "sandbox");
            assert_eq!(l["kubeclaw.io/sandbox"], network.as_str());
            assert_eq!(l["kubeclaw.io/warm"], "true");
            assert_eq!(l["kubeclaw.io/warm-id"], "00000000-0000-0000-0000-000000000007");
            assert_eq!(pod["spec"]["activeDeadlineSeconds"], 3600);
            assert_eq!(pod["spec"]["restartPolicy"], "Never");
            assert_eq!(pod["spec"]["enableServiceLinks"], false);
            assert_eq!(pod["spec"]["automountServiceAccountToken"], false);
            assert_eq!(pod["spec"]["runtimeClassName"], "gvisor");
            assert_eq!(pod["spec"]["containers"][0]["command"], json!(["/.kubeclaw/exec", "serve"]));
            assert_eq!(pod["spec"]["containers"][0]["name"], crate::jobs::TOOL_CONTAINER_NAME);
            assert!(pod["spec"]["containers"][0].get("stdin").is_none());
            // The install init container is still there, writing /.kubeclaw/exec.
            assert_eq!(pod["spec"]["initContainers"][0]["args"], json!(["install", "/.kubeclaw/exec"]));
            // /work comes from the WorkSource (emptyDir, clamped).
            let work = pod["spec"]["volumes"].as_array().unwrap().iter().find(|v| v["name"] == "work").unwrap();
            assert_eq!(work["emptyDir"]["sizeLimit"], "128Mi");
            // No token anywhere, in any mode.
            assert!(!pod.to_string().contains("\"token\""), "{network:?}");
            // `none`: no workload label (the deny policy selects it by the sandbox label).
            assert_eq!(l.get("kubeclaw.io/workload").is_none(), network == SandboxNetwork::None);
        }
    }

    #[test]
    fn a_non_sandbox_row_is_refused_and_the_per_call_job_keeps_its_shape() {
        let mut s = spec(SandboxNetwork::None);
        s.tool.sandbox = None;
        assert!(build_warm_pod("ns", &s, "d", "i", 256, 64, EgressChoice::None).is_err());
        for network in [SandboxNetwork::None, SandboxNetwork::Broker, SandboxNetwork::Profile] {
            let t = sandbox_row(network, None);
            let job = per_call_job(&t);
            assert_eq!(job["kind"], "Job");
            assert_eq!(job["spec"]["template"]["spec"]["containers"][0]["stdin"], true);
            assert_eq!(job["spec"]["template"]["spec"]["containers"][0]["command"], json!(["/.kubeclaw/exec"]));
            assert_eq!(job["spec"]["template"]["spec"]["restartPolicy"], "Never");
            assert_eq!(job["spec"]["activeDeadlineSeconds"], 30);
        }
    }

    #[test]
    fn warm_exec_line_is_one_newline_terminated_line() {
        // Compact serde_json escapes newlines inside strings, so a serialised spec never holds a raw one.
        let spec = json!({"v":1,"argv":["/bin/sh","-c","a\nb\r\nc"],"stdin":"x\ny\n","cwd":"/work","env":{"K":"l1\nl2"}});
        let bytes = serde_json::to_vec(&spec).unwrap();
        assert!(!bytes.contains(&b'\n'), "compact JSON has no raw newline");
        let line = warm_exec_line(&bytes).unwrap();
        assert_eq!(line.iter().filter(|b| **b == b'\n').count(), 1);
        assert_eq!(line.last(), Some(&b'\n'));
        assert_eq!(serde_json::from_slice::<Value>(&line).unwrap(), spec);
        // A caller-supplied trailing newline is not doubled; an embedded one is refused.
        assert_eq!(warm_exec_line(&line).unwrap(), line);
        assert!(warm_exec_line(b"{\"v\":\n1}").is_err());
    }

    #[tokio::test]
    async fn read_capped_returns_the_bytes_up_to_the_cap_and_aborts_beyond_it() {
        let data = vec![7u8; 20_000];
        assert_eq!(read_capped(&data[..], 20_000).await.unwrap(), data);
        assert_eq!(read_capped(&b""[..], 0).await.unwrap(), Vec::<u8>::new());
        assert!(matches!(read_capped(&data[..], 19_999).await, Err(crate::jobs::WarmExecError::OutputTooLarge)));
        assert!(matches!(read_capped(&data[..], 0).await, Err(crate::jobs::WarmExecError::OutputTooLarge)));
        // An endless reader is cut off at the cap (never buffered without bound).
        let r = tokio::io::repeat(1u8);
        assert!(matches!(read_capped(r, 100_000).await, Err(crate::jobs::WarmExecError::OutputTooLarge)));
    }

    #[test]
    fn warm_pod_of_maps_phase_labels_and_deletion() {
        let p: Pod = serde_json::from_value(json!({
            "metadata": {"name": "p", "creationTimestamp": "2026-11-26T10:00:00Z",
                "labels": {"kubeclaw.io/warm-id": "00000000-0000-0000-0000-000000000007"},
                "deletionTimestamp": "2026-11-26T11:00:00Z"},
            "status": {"phase": "Running"}
        }))
        .unwrap();
        let w = warm_pod_of(&p);
        assert_eq!(w.phase, crate::jobs::WarmPhase::Running);
        assert_eq!(w.warm_id, Some(uuid::Uuid::from_u128(7)));
        assert!(w.deleting);
        assert_eq!(w.created.to_rfc3339(), "2026-11-26T10:00:00+00:00");
        let q: Pod = serde_json::from_value(json!({"metadata": {"name": "q", "labels": {"kubeclaw.io/warm-id": "nope"}}})).unwrap();
        let w = warm_pod_of(&q);
        assert_eq!((w.phase, w.warm_id, w.deleting), (crate::jobs::WarmPhase::Unknown, None, false));
    }

    #[tokio::test]
    async fn warm_pod_calls_hit_the_namespaced_pod_api() {
        use super::background_tests::{path_of, route_client, runner, status_json};
        use crate::jobs::JobRunner;
        let not_found = json!({"apiVersion": "v1", "kind": "Status", "status": "Failure", "reason": "NotFound", "code": 404, "message": "pods \"gone\" not found"}).to_string();
        let (client, seen) = route_client(move |method, path, _| match (method, path_of(path)) {
            ("POST", p) if p.ends_with("/namespaces/kubeclaw/pods") => (201, json!({"metadata": {"name": "kc-warm-1"}}).to_string()),
            ("DELETE", p) if p.ends_with("/pods/gone") => (404, not_found.clone()),
            ("GET", p) if p.ends_with("/pods/gone") => (404, not_found.clone()),
            ("DELETE", p) if p.ends_with("/pods/there") => (200, json!({"metadata": {"name": "there"}}).to_string()),
            ("GET", p) if p.ends_with("/pods/there") => (200, json!({"metadata": {"name": "there"}, "status": {"phase": "Running"}}).to_string()),
            ("GET", p) if p.ends_with("/pods/pending") => (200, json!({"metadata": {"name": "pending"}, "status": {"phase": "Failed"}}).to_string()),
            ("GET", p) if p.ends_with("/pods") => (200, json!({"apiVersion": "v1", "kind": "PodList", "metadata": {}, "items": [
                {"metadata": {"name": "a", "creationTimestamp": "2026-11-26T10:00:00Z", "labels": {"kubeclaw.io/warm-id": "00000000-0000-0000-0000-000000000007"}}, "status": {"phase": "Pending"}}
            ]}).to_string()),
            _ => (404, status_json(404)),
        });
        let r = runner(client);
        assert!(!r.warm_available(), "unavailable until the probe allowed it");
        r.warm_start(&spec(SandboxNetwork::Broker)).await.unwrap();
        {
            let seen = seen.lock().unwrap();
            let (_, _, body) = seen.iter().find(|(m, p, _)| m == "POST" && p.contains("/namespaces/kubeclaw/pods")).unwrap();
            let pod: Value = serde_json::from_slice(body).unwrap();
            assert_eq!(pod["kind"], "Pod");
            assert_eq!(pod["metadata"]["labels"]["kubeclaw.io/warm"], "true");
        }
        r.warm_delete("there").await.unwrap();
        r.warm_delete("gone").await.unwrap();
        {
            let seen = seen.lock().unwrap();
            let (_, p, body) = seen.iter().find(|(m, p, _)| m == "DELETE" && p.contains("/pods/there")).unwrap();
            let v: Value = serde_json::from_slice(body).unwrap();
            assert_eq!(v["gracePeriodSeconds"], 5, "{p}");
        }
        assert!(r.warm_pod_exists("there").await.unwrap());
        assert!(!r.warm_pod_exists("gone").await.unwrap());
        r.warm_wait_running("there", Duration::from_secs(2)).await.unwrap();
        assert!(r.warm_wait_running("pending", Duration::from_secs(2)).await.is_err(), "Failed ends the wait");
        let pods = r.warm_pods().await.unwrap();
        assert_eq!(pods.len(), 1);
        assert_eq!(pods[0].phase, crate::jobs::WarmPhase::Pending);
        let seen = seen.lock().unwrap();
        let list = seen.iter().find(|(m, p, _)| m == "GET" && p.contains("labelSelector")).expect("a label-selected list");
        assert!(list.1.contains("kubeclaw.io%2Fsource%3Dsandbox%2Ckubeclaw.io%2Fwarm%3Dtrue") || list.1.contains("kubeclaw.io/source=sandbox,kubeclaw.io/warm=true"), "{}", list.1);
    }

    #[tokio::test]
    async fn the_probe_caches_the_access_review_answer() {
        use super::background_tests::{path_of, route_client, runner};
        use crate::jobs::JobRunner;
        for allowed in [true, false] {
            let (client, seen) = route_client(move |method, path, _| match (method, path_of(path)) {
                ("POST", p) if p.ends_with("/selfsubjectaccessreviews") => (201, json!({"apiVersion": "authorization.k8s.io/v1", "kind": "SelfSubjectAccessReview", "metadata": {}, "spec": {}, "status": {"allowed": allowed}}).to_string()),
                _ => (500, String::new()),
            });
            let r = runner(client);
            assert_eq!(r.probe_warm_exec().await, allowed);
            assert_eq!(r.warm_available(), allowed);
            let seen = seen.lock().unwrap();
            let body: Value = serde_json::from_slice(&seen[0].2).unwrap();
            assert_eq!(body["spec"]["resourceAttributes"], json!({"namespace": "kubeclaw", "verb": "create", "group": "", "resource": "pods", "subresource": "exec"}));
        }
    }

    #[tokio::test]
    async fn the_default_runner_methods_refuse_and_the_fake_keeps_state() {
        use crate::jobs::{DisabledJobRunner, FakeJobRunner, JobRunner, WarmExecError};
        let d = DisabledJobRunner;
        let s = spec(SandboxNetwork::None);
        assert!(!d.warm_available());
        assert!(d.warm_start(&s).await.unwrap_err().to_string().contains("warm sandboxes are not available"));
        assert!(d.warm_pods().await.is_err() && d.warm_delete("p").await.is_err() && d.warm_pod_exists("p").await.is_err());
        assert!(matches!(d.warm_exec("p", vec![], Duration::from_secs(1), 10).await, Err(WarmExecError::Connection(_))));

        let f = FakeJobRunner::new(Default::default());
        assert!(f.warm_available());
        f.warm_start(&s).await.unwrap();
        f.warm_wait_running("kc-warm-1", Duration::from_secs(1)).await.unwrap();
        assert!(f.warm_pod_exists("kc-warm-1").await.unwrap());
        assert_eq!(f.warm_pods().await.unwrap().len(), 1);
        let out = f.warm_exec("kc-warm-1", br#"{"v":1,"argv":["/bin/ls","/work"]}"#.to_vec(), Duration::from_secs(1), 4096).await.unwrap();
        let v: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v["content"][0]["text"], "/bin/ls /work");
        assert_eq!(v["_meta"]["kubeclaw/exec"]["exit_code"], 0);
        f.script_warm_exec(Err(WarmExecError::Deadline));
        assert!(matches!(f.warm_exec("kc-warm-1", vec![], Duration::from_secs(1), 4096).await, Err(WarmExecError::Deadline)));
        assert!(matches!(f.warm_exec("kc-warm-1", br#"{"argv":["a"]}"#.to_vec(), Duration::from_secs(1), 5).await, Err(WarmExecError::OutputTooLarge)));
        assert_eq!((f.warm_starts(), f.warm_execs()), (1, 3));
        f.warm_delete("kc-warm-1").await.unwrap();
        f.warm_delete("kc-warm-1").await.unwrap();
        assert_eq!((f.warm_deletes(), f.warm_pod_exists("kc-warm-1").await.unwrap()), (2, false));
        f.set_warm_start_fails(true);
        assert!(f.warm_start(&s).await.is_err());
        f.set_warm_start_fails(false);
        f.set_warm_wait_fails(true);
        f.warm_start(&s).await.unwrap();
        assert!(f.warm_wait_running("kc-warm-1", Duration::from_secs(1)).await.is_err());
    }

    use super::background_tests::status_json;

    fn access_review(allowed: bool) -> (u16, String) {
        (201, json!({"apiVersion": "authorization.k8s.io/v1", "kind": "SelfSubjectAccessReview", "metadata": {}, "spec": {}, "status": {"allowed": allowed}}).to_string())
    }

    #[tokio::test]
    async fn a_transient_probe_failure_is_not_cached_and_a_later_probe_decides() {
        use super::background_tests::{path_of, route_client, runner};
        use crate::jobs::JobRunner;
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let c = calls.clone();
        let (client, _seen) = route_client(move |method, path, _| match (method, path_of(path)) {
            ("POST", p) if p.ends_with("/selfsubjectaccessreviews") => {
                if c.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 { (500, status_json(500)) } else { access_review(true) }
            }
            _ => (500, String::new()),
        });
        let r = runner(client);
        assert!(!r.probe_warm_exec().await, "the first probe failed");
        assert!(!r.warm_available(), "unknown counts as unavailable, and is not a cached denial");
        assert_eq!(r.warm_probe.state.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(r.probe_warm_exec().await, "the next probe is allowed");
        assert!(r.warm_available());
    }

    #[tokio::test]
    async fn warm_available_reprobes_in_the_background_while_the_answer_is_unknown() {
        use super::background_tests::{path_of, route_client, runner};
        use crate::jobs::JobRunner;
        let (client, seen) = route_client(move |method, path, _| match (method, path_of(path)) {
            ("POST", p) if p.ends_with("/selfsubjectaccessreviews") => access_review(true),
            _ => (500, String::new()),
        });
        let r = runner(client);
        assert!(!r.warm_available(), "the first call answers false and starts a probe");
        let t = std::time::Instant::now();
        while !r.warm_available() {
            assert!(t.elapsed() < Duration::from_secs(5), "the background probe never landed");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(seen.lock().unwrap().iter().filter(|(m, _, _)| m == "POST").count(), 1, "one probe, not one per call");
    }

    #[tokio::test]
    async fn wait_running_tolerates_three_transient_errors_but_not_a_missing_or_deleting_pod() {
        use super::background_tests::{path_of, route_client, runner};
        use crate::jobs::JobRunner;
        let n = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (n1, n2) = (n.clone(), n.clone());
        let (client, _s) = route_client(move |method, path, _| match (method, path_of(path)) {
            ("GET", p) if p.ends_with("/pods/flaky") => {
                if n1.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 3 { (500, status_json(500)) } else { (200, json!({"metadata": {"name": "flaky"}, "status": {"phase": "Running"}}).to_string()) }
            }
            ("GET", p) if p.ends_with("/pods/down") => {
                n2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                (500, status_json(500))
            }
            ("GET", p) if p.ends_with("/pods/dying") => (200, json!({"metadata": {"name": "dying", "deletionTimestamp": "2026-11-26T10:00:00Z"}, "status": {"phase": "Running"}}).to_string()),
            _ => (404, status_json(404)),
        });
        let r = runner(client);
        r.warm_wait_running("flaky", Duration::from_secs(20)).await.unwrap();
        assert_eq!(n.load(std::sync::atomic::Ordering::SeqCst), 4);
        n.store(0, std::sync::atomic::Ordering::SeqCst);
        assert!(r.warm_wait_running("down", Duration::from_secs(20)).await.is_err());
        assert_eq!(n.load(std::sync::atomic::Ordering::SeqCst), 4, "the 4th consecutive error is fatal");
        let e = r.warm_wait_running("dying", Duration::from_secs(20)).await.unwrap_err();
        assert!(e.to_string().contains("deleted"), "{e}");
        let e = r.warm_wait_running("missing", Duration::from_secs(20)).await.unwrap_err();
        assert!(e.to_string().contains("does not exist"), "{e}");
    }

    #[tokio::test]
    async fn a_403_on_create_is_recognised_as_not_enabled_and_other_errors_are_not() {
        use super::background_tests::{path_of, route_client, runner};
        use crate::jobs::JobRunner;
        for (code, forbidden) in [(403u16, true), (500, false)] {
            let (client, _s) = route_client(move |method, path, _| match (method, path_of(path)) {
                ("POST", p) if p.ends_with("/namespaces/kubeclaw/pods") => (code, status_json(code)),
                _ => (404, status_json(404)),
            });
            let e = runner(client).warm_start(&spec(SandboxNetwork::Broker)).await.unwrap_err();
            assert_eq!(warm_forbidden(&e), forbidden, "{e:#}");
        }
        assert!(!warm_forbidden(&anyhow::anyhow!("plain")));
    }

    #[test]
    fn a_warm_pod_needs_a_lifetime_of_at_least_a_second() {
        let mut s = spec(SandboxNetwork::None);
        s.lifetime = Duration::from_millis(900);
        assert!(build_warm_pod("ns", &s, "d", "i", 256, 64, EgressChoice::None).is_err());
        s.lifetime = Duration::from_secs(1);
        assert_eq!(warm_pod(&s)["spec"]["activeDeadlineSeconds"], 1);
    }

    #[tokio::test]
    async fn the_fake_enforces_running_pods_one_line_specs_and_models_a_slow_delete() {
        use crate::jobs::{FakeJobRunner, JobRunner, WarmExecError, WarmPhase};
        let f = FakeJobRunner::new(Default::default());
        let s = spec(SandboxNetwork::None);
        f.warm_start(&s).await.unwrap();
        let ok = br#"{"v":1,"argv":["/bin/true"]}"#.to_vec();
        f.set_warm_phase("kc-warm-1", WarmPhase::Pending);
        assert!(matches!(f.warm_exec("kc-warm-1", ok.clone(), Duration::from_secs(1), 4096).await, Err(WarmExecError::Connection(_))));
        f.set_warm_phase("kc-warm-1", WarmPhase::Running);
        assert!(f.warm_exec("kc-warm-1", ok.clone(), Duration::from_secs(1), 4096).await.is_ok());
        let multi = b"{\"v\":1,\n\"argv\":[]}".to_vec();
        assert!(matches!(f.warm_exec("kc-warm-1", multi, Duration::from_secs(1), 4096).await, Err(WarmExecError::Connection(_))));

        f.set_warm_id_hidden("kc-warm-1", true);
        assert_eq!(f.warm_pods().await.unwrap()[0].warm_id, None);
        f.set_warm_id_hidden("kc-warm-1", false);
        assert_eq!(f.warm_pods().await.unwrap()[0].warm_id, Some(s.warm_id));

        f.set_warm_delete_leaves_pod(true);
        f.warm_delete("kc-warm-1").await.unwrap();
        assert!(f.warm_pod_exists("kc-warm-1").await.unwrap());
        assert!(f.warm_pods().await.unwrap()[0].deleting);
        f.set_warm_delete_leaves_pod(false);
        f.warm_delete("kc-warm-1").await.unwrap();
        assert!(!f.warm_pod_exists("kc-warm-1").await.unwrap());
    }
}
