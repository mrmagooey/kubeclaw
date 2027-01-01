//! Managed-volume helpers (pod/PVC label readers) and the managed-volume mount/PVC tests.

use super::*;
#[cfg(test)]
use super::background::background_tests;
#[cfg(test)]
use super::spec::sandbox_tests;

/// True when any `kubeclaw.io/volume-id-<n>` label of `p` equals `id`.
pub(super) fn pod_has_volume(p: &Pod, id: uuid::Uuid) -> bool {
    let id = id.to_string();
    p.metadata.labels.iter().flatten().any(|(k, v)| k.starts_with(crate::jobs::VOLUME_ID_POD_LABEL_PREFIX) && *v == id)
}

pub(super) fn managed_pvc_of(p: &PersistentVolumeClaim) -> crate::jobs::ManagedPvc {
    crate::jobs::ManagedPvc {
        name: p.metadata.name.clone().unwrap_or_default(),
        volume_id: p
            .metadata
            .labels
            .as_ref()
            .and_then(|l| l.get(crate::jobs::VOLUME_ID_LABEL))
            .and_then(|v| uuid::Uuid::parse_str(v).ok()),
        created: p.metadata.creation_timestamp.as_ref().map_or_else(chrono::Utc::now, |t| t.0),
        owned: p.metadata.owner_references.as_ref().is_some_and(|o| !o.is_empty()),
        deleting: p.metadata.deletion_timestamp.is_some(),
        class: p.metadata.labels.as_ref().and_then(|l| l.get(crate::jobs::VOLUME_CLASS_LABEL)).cloned(),
        size: p
            .spec
            .as_ref()
            .and_then(|s| s.resources.as_ref())
            .and_then(|r| r.requests.as_ref())
            .and_then(|r| r.get("storage"))
            .map(|q| q.0.clone()),
    }
}

#[cfg(test)]
mod volume_tests {
    use super::background_tests::{path_of, route_client, runner, status_json};
    use super::*;
    use crate::jobs::{JobRunner, VolumeMount, VolumeSpec};
    use serde_json::{json, Value};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    fn row() -> ToolManifestRow {
        serde_json::from_value(json!({
            "name": "voltool", "image": "example.com/x@sha256:1111111111111111111111111111111111111111111111111111111111111111",
            "description": "d", "args_json_schema": {}, "credentials": [], "resources": {}, "timeout_seconds": 30, "needs_workspace": false
        }))
        .unwrap()
    }

    fn inv(mounts: Vec<VolumeMount>) -> ToolInvocation {
        ToolInvocation {
            exec_spec: None,
            mounts,
            job_id: None,
            tool: "voltool".into(),
            arguments: json!({}),
            turn_id: "turn-00000001".into(),
            workspace: "/workspace/turn-00000001".into(),
            scope: kubeclaw_broker::ScopeClaim::Unscoped,
            egress_admitted: None,
        }
    }

    fn job(t: &ToolManifestRow, i: &ToolInvocation) -> Value {
        let j = build_job_spec("ns", "job-1", t, i, "tok", &BTreeMap::new(), "10.96.0.53", "img:init", None, false, false).unwrap();
        serde_json::to_value(j).unwrap()
    }

    /// An id whose first 12 hex digits (the PVC name suffix) are `n`.
    fn vid(n: u128) -> uuid::Uuid {
        uuid::Uuid::from_u128(n << 80)
    }

    fn managed(path: &str, ro: bool, id: u128) -> VolumeMount {
        let id = vid(id);
        VolumeMount { claim: crate::jobs::volume_pvc_name(id), path: path.into(), read_only: ro, volume_id: Some(id) }
    }

    fn deployment(path: &str) -> VolumeMount {
        VolumeMount { claim: "shared-data".into(), path: path.into(), read_only: true, volume_id: None }
    }

    #[test]
    fn mounts_append_volumes_and_mounts_after_every_existing_one_in_order() {
        let t = row();
        let base = job(&t, &inv(vec![]));
        let withm = job(&t, &inv(vec![managed("/data", false, 1), deployment("/ref")]));
        let pod = &withm["spec"]["template"]["spec"];
        let base_pod = &base["spec"]["template"]["spec"];
        let names: Vec<&str> = pod["volumes"].as_array().unwrap().iter().map(|v| v["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["token", "scratch", "vol-0", "vol-1"]);
        assert_eq!(pod["volumes"][2]["persistentVolumeClaim"], json!({"claimName": "kc-vol-000000000001", "readOnly": false}));
        assert_eq!(pod["volumes"][3]["persistentVolumeClaim"], json!({"claimName": "shared-data", "readOnly": true}));
        let mounts = pod["containers"][0]["volumeMounts"].as_array().unwrap();
        let base_mounts = base_pod["containers"][0]["volumeMounts"].as_array().unwrap();
        assert_eq!(&mounts[..base_mounts.len()], &base_mounts[..], "existing mounts keep their place");
        assert_eq!(mounts[base_mounts.len()], json!({"name": "vol-0", "mountPath": "/data", "readOnly": false}));
        assert_eq!(mounts[base_mounts.len() + 1], json!({"name": "vol-1", "mountPath": "/ref", "readOnly": true}));
        assert_eq!(&pod["volumes"].as_array().unwrap()[..2], &base_pod["volumes"].as_array().unwrap()[..]);
    }

    #[test]
    fn labels_and_fs_group_change_policy_appear_only_with_a_managed_mount() {
        let t = row();
        let none = job(&t, &inv(vec![]));
        assert!(none["spec"]["template"]["spec"]["securityContext"].get("fsGroupChangePolicy").is_none());
        let labels = none["spec"]["template"]["metadata"]["labels"].as_object().unwrap();
        assert!(!labels.keys().any(|k| k.starts_with("kubeclaw.io/volume")), "{labels:?}");

        // A deployment claim alone is not managed: no labels, no policy.
        let dep = job(&t, &inv(vec![deployment("/ref")]));
        assert!(dep["spec"]["template"]["spec"]["securityContext"].get("fsGroupChangePolicy").is_none());
        assert!(!dep["spec"]["template"]["metadata"]["labels"].as_object().unwrap().keys().any(|k| k.starts_with("kubeclaw.io/volume")));

        let (a, b) = (vid(0xa), vid(0xb));
        let m = job(&t, &inv(vec![managed("/a", false, 0xa), deployment("/ref"), managed("/b", true, 0xb)]));
        let sc = &m["spec"]["template"]["spec"]["securityContext"];
        assert_eq!(sc["fsGroupChangePolicy"], "OnRootMismatch");
        assert_eq!(sc["fsGroup"], 65532);
        let l = &m["spec"]["template"]["metadata"]["labels"];
        assert_eq!(l["kubeclaw.io/volumes"], "true");
        assert_eq!(l["kubeclaw.io/volume-id-0"], a.to_string());
        assert_eq!(l["kubeclaw.io/volume-id-2"], b.to_string(), "the label index is the mount's position");
        assert!(l.get("kubeclaw.io/volume-id-1").is_none(), "a deployment claim carries no id label");
        // The tier/tool/workload labels are untouched.
        assert_eq!(l["kubeclaw.io/workload"], "true");
        assert_eq!(l["kubeclaw.io/tool"], "voltool");
    }

    #[test]
    fn a_call_without_mounts_is_unchanged_from_the_golden() {
        // The goldens themselves (job-unprofiled.json, per_call_job_*.json) are checked by their own tests, which build with
        // no mounts; here: the mounts field alone changes nothing about the document.
        let t = row();
        let plain = job(&t, &inv(vec![]));
        let text = plain.to_string();
        assert!(!text.contains("persistentVolumeClaim") && !text.contains("fsGroupChangePolicy") && !text.contains("vol-0"));
    }

    fn sandbox_job(mounts: Vec<VolumeMount>) -> anyhow::Result<Value> {
        let sb = super::sandbox_tests::sandbox_row(crate::jobs::SandboxNetwork::Broker, None);
        let mut i = inv(mounts);
        i.tool = sb.name.clone();
        build_job_spec("ns", "job-1", &sb, &i, "tok", &BTreeMap::new(), "10.96.0.53", "img:init", None, false, false).map(|j| serde_json::to_value(j).unwrap())
    }

    #[test]
    fn a_sandbox_work_mount_replaces_the_emptydir_and_keeps_home_labels_and_policy() {
        let plain = sandbox_job(vec![]).unwrap();
        let j = sandbox_job(vec![managed("/work", false, 7)]).unwrap();
        let pod = &j["spec"]["template"]["spec"];
        let work: Vec<&Value> = pod["volumes"].as_array().unwrap().iter().filter(|v| v["name"] == "work").collect();
        assert_eq!(work.len(), 1, "exactly one work volume");
        assert_eq!(work[0], &json!({"name": "work", "persistentVolumeClaim": {"claimName": "kc-vol-000000000007", "readOnly": false}}));
        assert!(pod["volumes"].as_array().unwrap().iter().all(|v| v.get("emptyDir").is_none() || v["name"] != "work"));
        let mounts = pod["containers"][0]["volumeMounts"].as_array().unwrap();
        assert_eq!(mounts.iter().filter(|m| m["mountPath"] == "/work").count(), 1);
        assert_eq!(mounts.iter().find(|m| m["mountPath"] == "/work").unwrap()["name"], "work");
        let env = pod["containers"][0]["env"].as_array().unwrap();
        assert_eq!(env.last().unwrap(), &json!({"name": "HOME", "value": "/work"}));
        assert_eq!(pod["securityContext"]["fsGroupChangePolicy"], "OnRootMismatch");
        let l = &j["spec"]["template"]["metadata"]["labels"];
        assert_eq!(l["kubeclaw.io/volume-id-0"], vid(7).to_string());
        assert_eq!(l["kubeclaw.io/volumes"], "true");
        // Without the mount the work volume is the emptyDir, as before.
        assert!(plain["spec"]["template"]["spec"]["volumes"].as_array().unwrap().iter().any(|v| v["name"] == "work" && v.get("emptyDir").is_some()));
    }

    #[test]
    fn duplicate_mount_paths_and_a_non_sandbox_work_mount_are_refused() {
        let t = row();
        let dup = build_job_spec("ns", "j", &t, &inv(vec![managed("/d", false, 1), managed("/d", false, 2)]), "tok", &BTreeMap::new(), "10.96.0.53", "i", None, false, false);
        assert!(dup.unwrap_err().to_string().contains("share the path"));
        let w = build_job_spec("ns", "j", &t, &inv(vec![managed("/work", false, 1)]), "tok", &BTreeMap::new(), "10.96.0.53", "i", None, false, false);
        assert!(w.is_err());
        assert!(sandbox_job(vec![managed("/work", false, 1), deployment("/work")]).is_err());
    }

    fn spec(id: u128, sc: Option<&str>) -> VolumeSpec {
        let id = vid(id);
        VolumeSpec { pvc_name: crate::jobs::volume_pvc_name(id), volume_id: id, class: "scratch".into(), size_mib: 512, storage_class: sc.map(str::to_string) }
    }

    fn pvc_json(name: &str, labels: Value) -> Value {
        json!({"apiVersion": "v1", "kind": "PersistentVolumeClaim", "metadata": {"name": name, "labels": labels, "creationTimestamp": "2026-11-26T10:00:00Z"}, "spec": {"accessModes": ["ReadWriteOnce"]}})
    }

    #[test]
    fn a_listed_pvc_carries_its_class_label_and_storage_request() {
        let id = vid(0x1234).to_string();
        let mut j = pvc_json("kc-vol-000000001234", json!({"kubeclaw.io/volume": "true", "kubeclaw.io/volume-id": id, "kubeclaw.io/volume-class": "scratch"}));
        j["spec"]["resources"] = json!({"requests": {"storage": "512Mi"}});
        let p = managed_pvc_of(&serde_json::from_value(j).unwrap());
        assert_eq!((p.class.as_deref(), p.size.as_deref()), (Some("scratch"), Some("512Mi")));
        // Neither is required: a claim without the label or the request lists as `None`.
        let bare = managed_pvc_of(&serde_json::from_value(pvc_json("kc-vol-x", json!({"kubeclaw.io/volume": "true"}))).unwrap());
        assert_eq!((bare.class, bare.size), (None, None));
    }

    #[tokio::test]
    async fn volume_create_posts_an_ownerless_labelled_rwo_claim_and_omits_the_default_storage_class() {
        let (client, seen) = route_client(|method, path, body| match (method, path_of(path)) {
            ("POST", p) if p.ends_with("/persistentvolumeclaims") => (201, String::from_utf8(body.to_vec()).unwrap()),
            _ => (500, String::new()),
        });
        let r = runner(client);
        r.volume_create(&spec(0x1234, None)).await.unwrap();
        r.volume_create(&spec(0x1234, Some("fast"))).await.unwrap();
        let seen = seen.lock().unwrap();
        let a: Value = serde_json::from_slice(&seen[0].2).unwrap();
        let b: Value = serde_json::from_slice(&seen[1].2).unwrap();
        let id = vid(0x1234).to_string();
        assert_eq!(a["metadata"]["name"], "kc-vol-000000001234");
        assert_eq!(a["metadata"]["labels"], json!({"kubeclaw.io/volume": "true", "kubeclaw.io/volume-id": id, "kubeclaw.io/volume-class": "scratch"}));
        assert!(a["metadata"].get("ownerReferences").is_none());
        assert_eq!(a["spec"]["accessModes"], json!(["ReadWriteOnce"]));
        assert_eq!(a["spec"]["resources"]["requests"]["storage"], "512Mi");
        assert!(a["spec"].get("storageClassName").is_none());
        assert_eq!(b["spec"]["storageClassName"], "fast");
    }

    #[tokio::test]
    async fn a_409_adopts_only_a_claim_with_the_same_volume_id() {
        let id = vid(0x1234).to_string();
        for (existing_id, adopted) in [(id.clone(), true), (uuid::Uuid::from_u128(0x9999).to_string(), false)] {
            let (client, _s) = route_client(move |method, path, _| match (method, path_of(path)) {
                ("POST", _) => (409, status_json(409)),
                ("GET", p) if p.ends_with("/persistentvolumeclaims/kc-vol-000000001234") => {
                    (200, pvc_json("kc-vol-000000001234", json!({"kubeclaw.io/volume-id": existing_id})).to_string())
                }
                _ => (404, status_json(404)),
            });
            let r = runner(client).volume_create(&spec(0x1234, None)).await;
            assert_eq!(r.is_ok(), adopted, "{r:?}");
        }
    }

    #[tokio::test]
    async fn volume_delete_refuses_unless_name_label_and_id_agree_and_treats_404_as_done() {
        let id = vid(0xabcdef).to_string();
        let good = "kc-vol-000000abcdef";
        let deletes = Arc::new(AtomicUsize::new(0));
        let d = deletes.clone();
        let idc = id.clone();
        let (client, seen) = route_client(move |method, path, _| match (method, path_of(path)) {
            ("DELETE", _) => {
                d.fetch_add(1, Ordering::SeqCst);
                (200, pvc_json(good, json!({})).to_string())
            }
            ("GET", p) if p.ends_with(good) => (200, pvc_json(good, json!({"kubeclaw.io/volume": "true", "kubeclaw.io/volume-id": idc})).to_string()),
            ("GET", p) if p.ends_with("kc-vol-000000000001") => (200, pvc_json("kc-vol-000000000001", json!({"kubeclaw.io/volume-id": "00000000-0000-0000-0000-000000000001"})).to_string()),
            ("GET", p) if p.ends_with("kc-vol-000000000002") => {
                (200, pvc_json("kc-vol-000000000002", json!({"kubeclaw.io/volume": "true", "kubeclaw.io/volume-id": idc})).to_string())
            }
            ("GET", p) if p.ends_with("kc-vol-000000000003") => (200, pvc_json("kc-vol-000000000003", json!({"kubeclaw.io/volume": "true"})).to_string()),
            _ => (404, status_json(404)),
        });
        let r = runner(client);
        // Wrong names never reach the API.
        for bad in ["postgres-data", "kc-vol-ABCDEF000000", "kc-vol-abc", "kc-vol-000000abcdef0", "kc-vol-"] {
            assert!(r.volume_delete(bad).await.is_err(), "{bad}");
        }
        assert!(seen.lock().unwrap().is_empty(), "refused before any request");
        // Missing volume label, mismatched id, missing id label.
        for bad in ["kc-vol-000000000001", "kc-vol-000000000002", "kc-vol-000000000003"] {
            assert!(r.volume_delete(bad).await.is_err(), "{bad}");
        }
        assert_eq!(deletes.load(Ordering::SeqCst), 0);
        // A 404 is done; a matching claim is deleted.
        r.volume_delete("kc-vol-00000000ffff").await.unwrap();
        assert_eq!(deletes.load(Ordering::SeqCst), 0);
        r.volume_delete(good).await.unwrap();
        assert_eq!(deletes.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn exists_is_false_only_on_404_and_claim_info_maps_modes_and_labels() {
        let (client, _s) = route_client(|method, path, _| match (method, path_of(path)) {
            ("GET", p) if p.ends_with("/persistentvolumeclaims/shared") => {
                let mut v = pvc_json("shared", json!({"team": "data"}));
                v["spec"]["accessModes"] = json!(["ReadWriteMany", "ReadOnlyMany"]);
                (200, v.to_string())
            }
            ("GET", p) if p.ends_with("/persistentvolumeclaims/boom") => (500, status_json(500)),
            _ => (404, status_json(404)),
        });
        let r = runner(client);
        assert!(r.volume_exists("shared").await.unwrap());
        assert!(!r.volume_exists("gone").await.unwrap());
        assert!(r.volume_exists("boom").await.is_err(), "an error is not 'absent'");
        let info = r.volume_claim_info("shared").await.unwrap().unwrap();
        assert_eq!(info.access_modes, ["ReadWriteMany", "ReadOnlyMany"]);
        assert_eq!(info.labels, [("team".to_string(), "data".to_string())].into());
        assert!(r.volume_claim_info("gone").await.unwrap().is_none());
        assert!(r.volume_claim_info("boom").await.is_err());
    }

    #[tokio::test]
    async fn volumes_lists_by_label_and_maps_id_owner_and_deleting() {
        let (client, seen) = route_client(|method, path, _| match (method, path_of(path)) {
            ("GET", p) if p.ends_with("/persistentvolumeclaims") => {
                let mut owned = pvc_json("kc-vol-000000000002", json!({"kubeclaw.io/volume": "true"}));
                owned["metadata"]["ownerReferences"] = json!([{"apiVersion": "v1", "kind": "Pod", "name": "p", "uid": "u"}]);
                owned["metadata"]["deletionTimestamp"] = json!("2026-11-26T11:00:00Z");
                (200, json!({"apiVersion": "v1", "kind": "PersistentVolumeClaimList", "metadata": {}, "items": [
                    pvc_json("kc-vol-000000000001", json!({"kubeclaw.io/volume": "true", "kubeclaw.io/volume-id": "00000000-0000-0000-0000-000000000001"})),
                    owned
                ]}).to_string())
            }
            _ => (404, status_json(404)),
        });
        let v = runner(client).volumes().await.unwrap();
        assert!(seen.lock().unwrap()[0].1.contains("labelSelector=kubeclaw.io%2Fvolume%3Dtrue"), "{:?}", seen.lock().unwrap()[0].1);
        assert_eq!(v.len(), 2);
        assert_eq!(v[0].volume_id, Some(uuid::Uuid::from_u128(1)));
        assert!(!v[0].owned && !v[0].deleting);
        assert_eq!(v[0].created.to_rfc3339(), "2026-11-26T10:00:00+00:00");
        assert_eq!(v[1].volume_id, None);
        assert!(v[1].owned && v[1].deleting);
    }

    fn pod_with_labels(name: &str, labels: Value) -> Value {
        json!({"metadata": {"name": name, "labels": labels}, "status": {"phase": "Succeeded"}})
    }

    fn pod_list(items: Vec<Value>) -> String {
        json!({"apiVersion": "v1", "kind": "PodList", "metadata": {}, "items": items}).to_string()
    }

    #[tokio::test]
    async fn pods_with_volume_counts_any_phase_pod_with_any_volume_id_label_equal_to_the_id() {
        let id = uuid::Uuid::from_u128(5);
        let (client, seen) = route_client(move |method, path, _| match (method, path_of(path)) {
            ("GET", p) if p.ends_with("/pods") => (
                200,
                pod_list(vec![
                    pod_with_labels("a", json!({"kubeclaw.io/volumes": "true", "kubeclaw.io/volume-id-0": id.to_string()})),
                    pod_with_labels("b", json!({"kubeclaw.io/volumes": "true", "kubeclaw.io/volume-id-0": "x", "kubeclaw.io/volume-id-3": id.to_string()})),
                    pod_with_labels("c", json!({"kubeclaw.io/volumes": "true", "kubeclaw.io/volume-id-0": uuid::Uuid::from_u128(6).to_string()})),
                    pod_with_labels("d", json!({"kubeclaw.io/volumes": "true", "other": id.to_string()})),
                ]),
            ),
            _ => (404, status_json(404)),
        });
        let r = runner(client);
        assert_eq!(r.pods_with_volume(id).await.unwrap(), 2);
        assert!(seen.lock().unwrap()[0].1.contains("labelSelector=kubeclaw.io%2Fvolumes%3Dtrue"));
    }

    fn access_review(allowed: bool) -> (u16, String) {
        (201, json!({"apiVersion": "authorization.k8s.io/v1", "kind": "SelfSubjectAccessReview", "metadata": {}, "spec": {}, "status": {"allowed": allowed}}).to_string())
    }

    #[tokio::test]
    async fn the_volume_probe_asks_for_create_pvcs_and_caches_only_definitive_answers() {
        let calls = Arc::new(AtomicUsize::new(0));
        let c = calls.clone();
        let (client, seen) = route_client(move |method, path, _| match (method, path_of(path)) {
            ("POST", p) if p.ends_with("/selfsubjectaccessreviews") => match c.fetch_add(1, Ordering::SeqCst) {
                0 => (500, status_json(500)),
                1 => access_review(false),
                _ => access_review(true),
            },
            _ => (500, String::new()),
        });
        let r = runner(client);
        assert!(!r.probe_volumes().await, "transient failure");
        assert_eq!(r.volume_probe.state.load(Ordering::SeqCst), 0, "not cached");
        assert!(!r.volume_available());
        assert!(!r.probe_volumes().await, "denied");
        assert_eq!(r.volume_probe.state.load(Ordering::SeqCst), 2);
        // A definitive denial is cached: no further probes from volume_available.
        let before = calls.load(Ordering::SeqCst);
        for _ in 0..3 {
            assert!(!r.volume_available());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(calls.load(Ordering::SeqCst), before);
        let body: Value = serde_json::from_slice(&seen.lock().unwrap()[0].2).unwrap();
        assert_eq!(body["spec"]["resourceAttributes"]["resource"], "persistentvolumeclaims");
        assert_eq!(body["spec"]["resourceAttributes"]["group"], "", "persistentvolumeclaims are in the core API group");
        assert_eq!(body["spec"]["resourceAttributes"]["verb"], "create");
        assert!(body["spec"]["resourceAttributes"].get("subresource").is_none());
        assert_eq!(body["spec"]["resourceAttributes"]["namespace"], "kubeclaw");
    }

    #[tokio::test]
    async fn volume_available_reprobes_in_the_background_while_unknown_and_the_warm_probe_is_separate() {
        let (client, seen) = route_client(|method, path, _| match (method, path_of(path)) {
            ("POST", p) if p.ends_with("/selfsubjectaccessreviews") => access_review(true),
            _ => (500, String::new()),
        });
        let r = runner(client);
        assert!(!r.volume_available(), "the first call answers false and starts a probe");
        let t = std::time::Instant::now();
        while !r.volume_available() {
            assert!(t.elapsed() < Duration::from_secs(5), "the background probe never landed");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(seen.lock().unwrap().iter().filter(|(m, _, _)| m == "POST").count(), 1);
        assert_eq!(r.warm_probe.state.load(Ordering::SeqCst), 0, "warm answer untouched");
    }

    fn job_json(name: &str, deleting: bool) -> String {
        let mut v = json!({"apiVersion": "batch/v1", "kind": "Job", "metadata": {"name": name}, "spec": {"template": {"spec": {"containers": []}}}});
        if deleting {
            v["metadata"]["deletionTimestamp"] = json!("2026-11-26T11:00:00Z");
        }
        v.to_string()
    }

    #[tokio::test]
    async fn the_barrier_deletes_with_foreground_and_is_clear_once_the_job_is_404_and_no_pod_remains() {
        let id = uuid::Uuid::from_u128(5);
        let gets = Arc::new(AtomicUsize::new(0));
        let g = gets.clone();
        let (client, seen) = route_client(move |method, path, _| match (method, path_of(path)) {
            ("DELETE", p) if p.ends_with("/jobs/jb") => (200, job_json("jb", true)),
            ("GET", p) if p.ends_with("/jobs/jb") => {
                if g.fetch_add(1, Ordering::SeqCst) < 1 { (200, job_json("jb", true)) } else { (404, status_json(404)) }
            }
            ("GET", p) if p.ends_with("/pods") => (200, pod_list(vec![])),
            _ => (500, String::new()),
        });
        let r = runner(client);
        assert!(r.volume_release_barrier("jb", &[id], Duration::from_secs(10)).await.unwrap());
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0].0, "DELETE");
        let body: Value = serde_json::from_slice(&seen[0].2).unwrap();
        assert_eq!(body["propagationPolicy"], "Foreground");
        assert!(gets.load(Ordering::SeqCst) >= 2, "polled until the Job was gone");
    }

    #[tokio::test]
    async fn the_barrier_is_false_while_a_labelled_pod_remains_and_true_when_it_goes() {
        let id = uuid::Uuid::from_u128(5);
        let lists = Arc::new(AtomicUsize::new(0));
        let l = lists.clone();
        let stay = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let stay_h = stay.clone();
        let (client, _s) = route_client(move |method, path, _| match (method, path_of(path)) {
            ("DELETE", _) => (404, status_json(404)),
            ("GET", p) if p.contains("/jobs/") => (404, status_json(404)),
            ("GET", p) if p.ends_with("/pods") => {
                let n = l.fetch_add(1, Ordering::SeqCst);
                // The pod is present (any phase) for the first two lists only when the test wants it to.
                if stay_h.load(Ordering::SeqCst) || n < 1 {
                    (200, pod_list(vec![pod_with_labels("p", json!({"kubeclaw.io/volumes": "true", "kubeclaw.io/volume-id-0": id.to_string()}))]))
                } else {
                    (200, pod_list(vec![]))
                }
            }
            _ => (500, String::new()),
        });
        let r = runner(client);
        let t = std::time::Instant::now();
        assert!(!r.volume_release_barrier("jb", &[id], Duration::from_millis(1300)).await.unwrap(), "pods present until the timeout");
        assert!(t.elapsed() >= Duration::from_millis(1200) && t.elapsed() < Duration::from_secs(4));
        stay.store(false, Ordering::SeqCst);
        lists.store(0, Ordering::SeqCst);
        assert!(r.volume_release_barrier("jb", &[id], Duration::from_secs(10)).await.unwrap(), "clear once the pod is gone");
    }

    #[tokio::test]
    async fn the_barrier_never_reports_clear_on_api_errors_and_retries_a_failed_delete() {
        let id = uuid::Uuid::from_u128(5);
        let deletes = Arc::new(AtomicUsize::new(0));
        let d = deletes.clone();
        let (client, _s) = route_client(move |method, path, _| match (method, path_of(path)) {
            ("DELETE", _) => {
                if d.fetch_add(1, Ordering::SeqCst) == 0 { (500, status_json(500)) } else { (200, job_json("jb", true)) }
            }
            ("GET", p) if p.contains("/jobs/") => (200, job_json("jb", false)),
            _ => (500, status_json(500)),
        });
        let r = runner(client);
        assert!(!r.volume_release_barrier("jb", &[id], Duration::from_millis(1100)).await.unwrap());
        assert!(deletes.load(Ordering::SeqCst) >= 2, "the delete was asked again while the Job showed no deletionTimestamp");
    }

    fn tool_with_mounts_inv(mounts: Vec<VolumeMount>, job_id: uuid::Uuid) -> ToolInvocation {
        let mut i = inv(mounts);
        i.job_id = Some(job_id);
        i
    }

    async fn failed_create_delete_body(mounts: Vec<VolumeMount>) -> (String, Value) {
        let job_id = uuid::Uuid::from_u128(0x77);
        let (client, seen) = route_client(|method, path, _| match (method, path_of(path)) {
            ("POST", p) if p.ends_with("/secrets") => (201, "{\"apiVersion\":\"v1\",\"kind\":\"Secret\",\"metadata\":{}}".to_string()),
            ("POST", p) if p.ends_with("/jobs") => (500, status_json(500)),
            _ => (200, "{}".to_string()),
        });
        let r = runner(client);
        let t = row();
        let i = tool_with_mounts_inv(mounts, job_id);
        let res = r.attempt(&t, &i, &PrincipalId(uuid::Uuid::new_v4()), &[], None, None).await.unwrap();
        assert!(matches!(res, JobResult::Error { .. }));
        let name = tool_job_name(&t.name, &i.turn_id, job_id);
        let start = std::time::Instant::now();
        loop {
            {
                let seen = seen.lock().unwrap();
                if let Some(d) = seen.iter().find(|(m, p, _)| m == "DELETE" && p.contains("/jobs/")) {
                    assert!(d.1.contains(&name), "{} vs {name}", d.1);
                    return (name, serde_json::from_slice(&d.2).unwrap());
                }
            }
            if start.elapsed() > Duration::from_secs(3) {
                return (name, Value::Null);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn a_job_with_a_managed_mount_is_reaped_with_a_foreground_delete_even_when_create_fails() {
        let (_, body) = failed_create_delete_body(vec![managed("/data", false, 1)]).await;
        assert_eq!(body["propagationPolicy"], "Foreground");
    }

    #[tokio::test]
    async fn a_job_without_a_managed_mount_is_reaped_with_a_background_delete_even_when_create_fails() {
        // C1: the guard is armed with the deterministic name before the Job create (the create may have landed).
        let (_, body) = failed_create_delete_body(vec![deployment("/ref")]).await;
        assert_eq!(body["propagationPolicy"], "Background");
        let (_, body) = failed_create_delete_body(vec![]).await;
        assert_eq!(body["propagationPolicy"], "Background");
    }

    #[test]
    fn the_job_name_is_deterministic_from_the_call_inputs() {
        let id = uuid::Uuid::from_u128(0xabcdef01_0000_0000_0000_000000000000);
        let t = row();
        let j = job_with_id(&t, id);
        assert_eq!(j["metadata"]["name"], tool_job_name(&t.name, "turn-00000001", id));
    }

    fn job_with_id(t: &ToolManifestRow, id: uuid::Uuid) -> Value {
        let j = build_job_spec("ns", &id.to_string(), t, &inv(vec![]), "tok", &BTreeMap::new(), "10.96.0.53", "img:init", None, false, false).unwrap();
        serde_json::to_value(j).unwrap()
    }

    #[tokio::test]
    async fn a_409_on_job_create_deletes_nothing_and_creates_no_secret() {
        let job_id = uuid::Uuid::from_u128(0x78);
        let (client, seen) = route_client(|method, path, _| match (method, path_of(path)) {
            ("POST", p) if p.ends_with("/secrets") => (201, "{\"apiVersion\":\"v1\",\"kind\":\"Secret\",\"metadata\":{}}".to_string()),
            ("POST", p) if p.ends_with("/jobs") => (409, status_json(409)),
            _ => (200, "{}".to_string()),
        });
        let r = runner(client);
        let t = row();
        let res = r.attempt(&t, &tool_with_mounts_inv(vec![managed("/data", false, 1)], job_id), &PrincipalId(uuid::Uuid::new_v4()), &[], None, None).await.unwrap();
        assert!(matches!(res, JobResult::Error { .. }));
        tokio::time::sleep(Duration::from_millis(300)).await;
        let seen = seen.lock().unwrap();
        let deletes: Vec<_> = seen.iter().filter(|(m, _, _)| m == "DELETE").map(|(_, p, _)| path_of(p).to_string()).collect();
        // C1: the Job comes first, so a conflict means the Secret was never attempted; the existing Job and any
        // Secret of the earlier call are not ours to delete.
        assert!(deletes.is_empty(), "nothing is deleted: {deletes:?}");
        assert!(!seen.iter().any(|(m, p, _)| m == "POST" && path_of(p).ends_with("/secrets")), "no Secret create");
    }

    #[tokio::test]
    async fn a_managed_mount_without_a_job_id_is_refused_before_anything_is_created() {
        let (client, seen) = route_client(|_, _, _| (200, "{}".to_string()));
        let r = runner(client);
        let res = r.run(&row(), &inv(vec![managed("/data", false, 1)]), &PrincipalId(uuid::Uuid::new_v4()), &[], None, None).await.unwrap();
        assert!(matches!(res, JobResult::Error { .. }));
        assert!(seen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn adopting_a_terminating_pvc_is_refused_and_delete_carries_the_uid_precondition() {
        let id = vid(0x1234).to_string();
        let (client, seen) = route_client(move |method, path, _| match (method, path_of(path)) {
            ("POST", _) => (409, status_json(409)),
            ("GET", p) if p.ends_with("/kc-vol-000000001234") => {
                let mut v = pvc_json("kc-vol-000000001234", json!({"kubeclaw.io/volume": "true", "kubeclaw.io/volume-id": id}));
                v["metadata"]["deletionTimestamp"] = json!("2026-11-26T11:00:00Z");
                v["metadata"]["uid"] = json!("uid-1");
                (200, v.to_string())
            }
            ("DELETE", _) => (200, "{}".to_string()),
            _ => (404, status_json(404)),
        });
        let r = runner(client);
        let e = r.volume_create(&spec(0x1234, None)).await.unwrap_err();
        assert!(e.to_string().contains("terminating"), "{e}");
        r.volume_delete("kc-vol-000000001234").await.unwrap();
        let seen = seen.lock().unwrap();
        let d = seen.iter().find(|(m, _, _)| m == "DELETE").unwrap();
        let body: Value = serde_json::from_slice(&d.2).unwrap();
        assert_eq!(body["preconditions"]["uid"], "uid-1");
    }
}
