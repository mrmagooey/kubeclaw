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
    assert_eq!(w, format!("rm -rf /tmp/* /tmp/.[!.]* 2>/dev/null; (\ncurl -s http://x; true\n)\necho {}", support::DONE_SENTINEL));
    assert!(w.starts_with("rm -rf /tmp/*"));
}

#[test]
fn exec_argv_has_timeout_prefix_pinned_context_env_before_sh_and_double_dash_before_env() {
    let cmd = support::exec_command("probe-1", &[("A", "1"), ("B", "x y")], "echo hi", 90);
    assert_eq!(cmd.get_program(), "timeout");
    let args: Vec<String> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
    assert_eq!(args[0], "90");
    assert_eq!(args[2], "--context");
    let pos = |w: &str| args.iter().position(|a| a == w).unwrap_or_else(|| panic!("{w} missing in {args:?}"));
    assert!(pos("exec") < pos("probe-1") && pos("probe-1") < pos("--") && pos("--") < pos("env"));
    assert!(pos("env") < pos("A=1") && pos("A=1") + 1 == pos("B=x y") && pos("B=x y") < pos("sh"));
    assert_eq!(&args[pos("sh")..pos("sh") + 2], ["sh", "-c"]);
    assert_eq!(args.len(), pos("sh") + 3, "the script is exactly one argv element");
    assert!(args.last().unwrap().ends_with(support::DONE_SENTINEL));
}

#[test]
fn sentinel_parsing_ok_stripped_err_when_missing_or_timed_out_ok_for_nonzero_script() {
    let s = support::DONE_SENTINEL;
    assert_eq!(support::parse_exec_output(&format!("EXTERNAL_EXIT=28\n{s}\n"), "warn\n", Some(0)).unwrap(), "EXTERNAL_EXIT=28\nwarn\n");
    // a non-zero exec status with the sentinel present (the script's status is contained by the subshell, see
    // a_script_exit_is_contained_and_the_sentinel_is_still_reached): still a result
    assert_eq!(support::parse_exec_output(&format!("X=1\n{s}\n"), "", Some(1)).unwrap(), "X=1\n");
    assert_eq!(support::parse_exec_output(&format!("{s}\n"), "", Some(0)).unwrap(), "");
    assert!(support::parse_exec_output("EXTERNAL_EXIT=0\n", "", Some(0)).is_err(), "no sentinel");
    assert!(support::parse_exec_output("", "Error from server (NotFound): pods \"p\" not found\n", Some(1)).is_err());
    assert!(support::parse_exec_output(&format!("partial\n{s}\n"), "", Some(124)).is_err(), "timeout is Err even with a sentinel");
}

#[test]
fn a_script_exit_is_contained_and_the_sentinel_is_still_reached() {
    // Runs only the containment part locally (never the /tmp-clearing prefix).
    let out = std::process::Command::new("sh").arg("-c").arg(support::contain_script("echo BEFORE=1; exit 3")).output().unwrap();
    assert!(out.status.success(), "the sentinel echo is the last command, so the shell exits 0: {out:?}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("BEFORE=1") && stdout.trim_end().ends_with(support::DONE_SENTINEL), "{stdout}");
    assert_eq!(support::parse_exec_output(&stdout, "", Some(0)).unwrap(), "BEFORE=1\n");
    // a trailing comment must not swallow the closing paren
    let out = std::process::Command::new("sh").arg("-c").arg(support::contain_script("echo A # trailing")).output().unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).trim_end().ends_with(support::DONE_SENTINEL));
}

#[test]
fn yaml_dq_round_trips_through_a_yaml_double_quoted_scalar() {
    let raw = "a \"q\" \\ back\nnl\rcr\ttab 'sq' %{http_code} literal \\n two chars, sub $(echo x) `y` $?";
    let doc = format!("command: [\"/bin/sh\", \"-c\", \"{}\"]\n", support::yaml_dq(raw));
    let v: serde_yaml::Value = serde_yaml::from_str(&doc).unwrap();
    assert_eq!(v["command"][2].as_str().unwrap(), raw);
}

#[test]
fn a_secret_mount_reaches_the_pod_manifest_and_the_key_but_an_empty_one_changes_nothing() {
    let with = labelled().with_secret_mount("dynamic-ca", "/ca");
    assert_ne!(with.key(), labelled().key());
    let m: serde_yaml::Value = serde_yaml::from_str(&with.pod_manifest("probe-p3", 7)).unwrap();
    assert_eq!(m["spec"]["volumes"][0]["secret"]["secretName"], "dynamic-ca");
    let c = &m["spec"]["containers"][0];
    assert_eq!(c["volumeMounts"][0]["mountPath"], "/ca");
    assert_eq!(c["volumeMounts"][0]["readOnly"], true);
    assert_eq!(c["volumeMounts"][0]["name"], m["spec"]["volumes"][0]["name"]);
    let plain: serde_yaml::Value = serde_yaml::from_str(&labelled().pod_manifest("probe-p4", 7)).unwrap();
    assert!(plain["spec"]["volumes"].is_null() && plain["spec"]["containers"][0]["volumeMounts"].is_null());
}
