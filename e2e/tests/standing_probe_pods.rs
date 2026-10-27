//! The standing probe pod's pure parts (docs/specs/2026-10-27-v2-test-speed.md D14, section 5.4). No cluster is contacted.
use support::{ProbeSpec, PROBE_POD_LABEL};

mod support;

fn labelled() -> ProbeSpec {
    ProbeSpec::curl(&[("kubeclaw.io/workload", "true")], true)
}

#[test]
fn probe_key_is_stable_and_distinguishes_labels_dns_image_and_service_account() {
    assert_eq!(labelled().key(), labelled().key());
    assert!(labelled().key().starts_with('p') && labelled().key().len() == 17, "{}", labelled().key());
    let others = [
        ProbeSpec::curl(&[], true),
        ProbeSpec::curl(&[("kubeclaw.io/workload", "true")], false),
        ProbeSpec::curl(&[("kubeclaw.io/workload", "true"), ("kubeclaw.io/other", "x")], true),
        ProbeSpec { image: "curlimages/curl:9".into(), ..labelled() },
        ProbeSpec { service_account: Some("sa".into()), ..labelled() },
    ];
    for o in &others {
        assert_ne!(o.key(), labelled().key(), "{o:?}");
    }
    // label order does not matter
    let a = ProbeSpec::curl(&[("a", "1"), ("b", "2")], false);
    let b = ProbeSpec::curl(&[("b", "2"), ("a", "1")], false);
    assert_eq!(a.key(), b.key());
}

#[test]
fn standing_pod_manifest_carries_the_job_labels_dns_and_sleep_and_the_sweep_label() {
    let m: serde_yaml::Value = serde_yaml::from_str(&labelled().pod_manifest("probe-p1", 4242)).unwrap();
    assert_eq!(m["kind"], "Pod");
    assert_eq!(m["metadata"]["name"], "probe-p1");
    let labels = &m["metadata"]["labels"];
    assert_eq!(labels["kubeclaw.io/workload"], "true", "the NetworkPolicy must select it exactly like the Job pod");
    assert_eq!(labels[PROBE_POD_LABEL], "4242");
    assert_eq!(m["spec"]["dnsPolicy"], "None");
    assert_eq!(m["spec"]["dnsConfig"]["nameservers"][0], "10.96.0.53");
    assert_eq!(m["spec"]["automountServiceAccountToken"], false);
    assert_eq!(m["spec"]["restartPolicy"], "Never");
    let c = &m["spec"]["containers"][0];
    assert_eq!(c["image"], "curlimages/curl:8.10.1");
    assert_eq!(c["command"][0], "sleep");
    // an unlabelled, default-dns spec has neither the workload label nor dnsPolicy
    let plain: serde_yaml::Value = serde_yaml::from_str(&ProbeSpec::curl(&[], false).pod_manifest("probe-p2", 1)).unwrap();
    assert!(plain["metadata"]["labels"]["kubeclaw.io/workload"].is_null());
    assert!(plain["spec"]["dnsPolicy"].is_null());
    assert_eq!(plain["metadata"]["labels"][PROBE_POD_LABEL], "1");
}

#[test]
fn the_job_canary_is_taken_exactly_once_per_process() {
    assert!(support::first_probe_in_process());
    assert!(!support::first_probe_in_process());
    assert!(!support::first_probe_in_process());
}

#[test]
fn exec_script_is_wrapped_to_clear_tmp_first_and_keeps_the_script_verbatim() {
    let w = support::wrap_script("curl -s http://x; true");
    assert_eq!(w, "rm -rf /tmp/* /tmp/.[!.]* 2>/dev/null; curl -s http://x; true");
    assert!(w.starts_with("rm -rf /tmp/*"));
}
