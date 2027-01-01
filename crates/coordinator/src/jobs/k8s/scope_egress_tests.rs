//! `egress_for_scope` at the per-call Job paths: what a scoped call creates, in which order, and what refuses it before anything exists.

use super::background::background_tests::{
    egress_runner, inv, path_of, posted_job, profiles_for, route_client, sandbox_tool, start_req,
    status_json, tool, touched_secrets, Seen,
};
use super::*;
use crate::jobs::{JobResult, SandboxNetwork};
use crate::target_scope_metrics::{refused_count, ScopedRefusal, COUNTERS};
use serde_json::{json, Value};

fn scoped(targets: Value) -> (kubeclaw_broker::ScopeClaim, uuid::Uuid) {
    let root = uuid::Uuid::new_v4();
    let scope = kubeclaw_broker::TargetScope::parse(&json!({ "targets": targets })).unwrap();
    (
        kubeclaw_broker::ScopeClaim::Scoped {
            root,
            scope: std::sync::Arc::new(scope),
        },
        root,
    )
}

fn cidr_scope() -> (kubeclaw_broker::ScopeClaim, uuid::Uuid) {
    scoped(json!([{"cidr": "198.51.100.0/24", "ports": [443]}]))
}

/// The gate on, with an allow-list that covers `cidr_scope()`'s target.
fn gated(r: K8sJobRunner) -> K8sJobRunner {
    gated_allowing(r, &["198.51.100.0/24"])
}

fn gated_allowing(r: K8sJobRunner, allow: &[&str]) -> K8sJobRunner {
    r.with_task_network_policies(TaskPolicyConfig {
        enabled: true,
        deny: crate::config::builtin_deny_cidrs(),
        allow: allow.iter().map(|a| a.parse().unwrap()).collect(),
    })
}

/// An apiserver that accepts policies, Jobs and Secrets; `policy_status` is the answer to a policy POST.
fn api(policy_status: u16) -> (kube::Client, Seen) {
    route_client(move |m, p, _| match (m, path_of(p)) {
        ("POST", p) if p.ends_with("/networkpolicies") && policy_status == 201 => {
            (201, "{}".to_string())
        }
        ("POST", p) if p.ends_with("/networkpolicies") => {
            (policy_status, status_json(policy_status))
        }
        ("POST", p) if p.ends_with("/jobs") => (
            201,
            json!({"metadata": {"name": "j", "uid": "u-1"}}).to_string(),
        ),
        ("POST", p) if p.ends_with("/secrets") => (201, "{}".to_string()),
        _ => (404, status_json(404)),
    })
}

/// `METHOD kind` for each request seen, in order (`networkpolicies`, `secrets`, `jobs`).
fn order(seen: &Seen) -> Vec<String> {
    seen.lock()
        .unwrap()
        .iter()
        .map(|(m, p, _)| format!("{m} {}", path_of(p).rsplit('/').next().unwrap_or("")))
        .collect()
}

fn pod_labels(job: &Value) -> &Value {
    &job["spec"]["template"]["metadata"]["labels"]
}

fn invocation(claim: kubeclaw_broker::ScopeClaim) -> ToolInvocation {
    let mut i = inv();
    i.scope = claim;
    i
}

fn who() -> PrincipalId {
    PrincipalId(uuid::Uuid::new_v4())
}

fn restricted_dns_profile(name: &str, image: &str) -> String {
    json!({"profiles": [{"name": "scan", "tools": [{"name": name, "image": image}], "dns": "restricted"}]}).to_string()
}

#[tokio::test]
async fn scoped_profile_job_ensures_policies_before_the_secret_and_the_job() {
    let _g = COUNTERS.lock().await;
    let t = sandbox_tool(SandboxNetwork::Profile);
    let (claim, root) = cidr_scope();
    let profiles = profiles_for(&t.sandbox.as_ref().unwrap().egress_name, &t.image);
    for background in [false, true] {
        let (client, seen) = api(201);
        let r = gated(egress_runner(client, &profiles));
        let mut i = invocation(claim.clone());
        i.tool = t.name.clone();
        if background {
            let mut req = start_req();
            req.tool = t.clone();
            req.inv = i;
            let _ = r.start_background(&req).await;
        } else {
            let _ = r.attempt(&t, &i, &who(), &[], None, None).await;
        }
        let o = order(&seen);
        let first_other = o
            .iter()
            .position(|l| !l.ends_with("networkpolicies"))
            .expect("a Job or Secret was sent");
        assert!(
            first_other >= 2,
            "the main and the dns policy come first (bg={background}): {o:?}"
        );
        assert!(
            o[..first_other].iter().all(|l| l == "POST networkpolicies"),
            "bg={background}: {o:?}"
        );
        assert!(
            !o[first_other..]
                .iter()
                .any(|l| l.ends_with("networkpolicies")),
            "bg={background}: {o:?}"
        );
        let job = posted_job(&seen).expect("the Job was created");
        let labels = pod_labels(&job);
        assert_eq!(
            labels["kubeclaw.io/workload"], "true",
            "the base policy selects it: bg={background}"
        );
        assert_eq!(
            labels["kubeclaw.io/task-scope"],
            root.to_string(),
            "bg={background}"
        );
        assert_eq!(
            labels["kubeclaw.io/task-scope-dns"], "cluster",
            "bg={background}"
        );
        assert!(
            labels.get("kubeclaw.io/egress-profile").is_none(),
            "a scoped pod never carries the profile label: bg={background}"
        );
    }
}

#[tokio::test]
async fn scoped_profile_pod_has_the_task_scope_label_and_not_the_profile_label() {
    let _g = COUNTERS.lock().await;
    // A registry tool with a restricted-dns profile: the task-scope label, no dns label, no profile label.
    let t = tool();
    let (claim, root) = cidr_scope();
    let (client, seen) = api(201);
    let r = gated(egress_runner(
        client,
        &restricted_dns_profile(&t.name, &t.image),
    ));
    let _ = r
        .attempt(&t, &invocation(claim), &who(), &[], None, None)
        .await;
    let job = posted_job(&seen).expect("the Job was created");
    let labels = pod_labels(&job);
    assert_eq!(labels["kubeclaw.io/workload"], "true");
    assert_eq!(labels["kubeclaw.io/task-scope"], root.to_string());
    assert!(
        labels.get("kubeclaw.io/task-scope-dns").is_none(),
        "{labels}"
    );
    assert!(
        labels.get("kubeclaw.io/egress-profile").is_none(),
        "{labels}"
    );
    // the profile's pod-level changes still apply
    assert_eq!(
        job["spec"]["template"]["spec"]["dnsConfig"]["nameservers"][0],
        "10.96.0.53"
    );
}

/// A scoped task's Job token is the scoped type and still names its Job.
#[tokio::test]
async fn a_scoped_job_token_is_broker_scoped_and_carries_the_jid() {
    let _g = COUNTERS.lock().await;
    let t = sandbox_tool(SandboxNetwork::Profile);
    let (claim, _) = cidr_scope();
    let profiles = profiles_for(&t.sandbox.as_ref().unwrap().egress_name, &t.image);
    for background in [false, true] {
        let (client, seen) = api(201);
        let r = gated(egress_runner(client, &profiles));
        let mut i = invocation(claim.clone());
        i.tool = t.name.clone();
        let want = if background {
            let mut req = start_req();
            req.tool = t.clone();
            req.inv = i;
            let _ = r.start_background(&req).await;
            req.task.0
        } else {
            let _ = r.attempt(&t, &i, &who(), &[], None, None).await;
            i.job_id.unwrap()
        };
        let secret = seen
            .lock()
            .unwrap()
            .iter()
            .find(|(m, p, _)| m == "POST" && path_of(p).ends_with("/secrets"))
            .map(|(_, _, b)| b.clone())
            .expect("a Secret was created");
        let body: Value = serde_json::from_slice(&secret).unwrap();
        let claims = r
            .keyring
            .verify(body["stringData"]["token"].as_str().unwrap())
            .unwrap();
        assert_eq!(claims.typ, "broker-scoped", "bg={background}");
        assert_eq!(claims.jid, want.to_string(), "bg={background}");
        assert_eq!(claims.workload, claims.jid, "bg={background}");
    }
}

#[tokio::test]
async fn cluster_dns_profile_adds_the_dns_label() {
    let _g = COUNTERS.lock().await;
    let t = tool();
    let (claim, _) = cidr_scope();
    let (client, seen) = api(201);
    let r = gated(egress_runner(client, &profiles_for(&t.name, &t.image)));
    let _ = r
        .attempt(&t, &invocation(claim), &who(), &[], None, None)
        .await;
    let job = posted_job(&seen).expect("the Job was created");
    assert_eq!(pod_labels(&job)["kubeclaw.io/task-scope-dns"], "cluster");
    assert_eq!(job["spec"]["template"]["spec"]["dnsPolicy"], "ClusterFirst");
}

/// Unscoped and gate-off pods are unchanged: the profile label, no task-scope labels.
#[tokio::test]
async fn unscoped_and_gate_off_pods_keep_today_s_labels() {
    let _g = COUNTERS.lock().await;
    let t = tool();
    for gate_on in [false, true] {
        let (client, seen) = api(201);
        let r = egress_runner(client, &profiles_for(&t.name, &t.image));
        let r = if gate_on { gated(r) } else { r };
        let _ = r.attempt(&t, &inv(), &who(), &[], None, None).await;
        let job = posted_job(&seen).expect("the Job was created");
        let labels = pod_labels(&job);
        assert_eq!(
            labels,
            &json!({"kubeclaw.io/workload": "true", "kubeclaw.io/tier": "t3", "kubeclaw.io/tool": t.name, "kubeclaw.io/egress-profile": "scan"}),
            "gate_on={gate_on}"
        );
        assert!(
            !order(&seen).iter().any(|l| l.ends_with("networkpolicies")),
            "an unscoped call writes no policy"
        );
    }
}

#[tokio::test]
async fn broker_and_none_pods_are_unchanged_when_scoped() {
    let _g = COUNTERS.lock().await;
    let (claim, _) = cidr_scope();
    for network in [SandboxNetwork::Broker, SandboxNetwork::None] {
        for gate_on in [false, true] {
            let t = sandbox_tool(network);
            let (client, seen) = api(201);
            let r = egress_runner(client, &profiles_for("box", &t.image));
            let r = if gate_on { gated(r) } else { r };
            let _ = r
                .attempt(&t, &invocation(claim.clone()), &who(), &[], None, None)
                .await;
            if network == SandboxNetwork::None {
                // refused or not by the sandbox readiness check; either way no scope label and no policy
                assert!(
                    !order(&seen).iter().any(|l| l.ends_with("networkpolicies")),
                    "{network:?}"
                );
                continue;
            }
            let job = posted_job(&seen).expect("a Job was created");
            let labels = pod_labels(&job);
            assert!(
                labels.get("kubeclaw.io/task-scope").is_none(),
                "{network:?} gate_on={gate_on}: {labels}"
            );
            assert!(
                labels.get("kubeclaw.io/egress-profile").is_none(),
                "{network:?}"
            );
            assert!(
                !order(&seen).iter().any(|l| l.ends_with("networkpolicies")),
                "{network:?}"
            );
        }
    }
}

#[tokio::test]
async fn a_host_only_scope_labels_the_pod_and_creates_no_main_policy() {
    let _g = COUNTERS.lock().await;
    let t = tool();
    let (claim, root) = scoped(json!([{"host": "a.example.test"}]));
    let (client, seen) = api(201);
    // a restricted-dns profile: no dns policy either, so no policy request at all
    let r = gated(egress_runner(
        client,
        &restricted_dns_profile(&t.name, &t.image),
    ));
    let res = r
        .attempt(&t, &invocation(claim), &who(), &[], None, None)
        .await
        .unwrap();
    assert!(
        !matches!(&res, JobResult::Error { stderr_tail, .. } if stderr_tail.contains("network rules")),
        "{res:?}"
    );
    assert!(
        !order(&seen).iter().any(|l| l.ends_with("networkpolicies")),
        "{:?}",
        order(&seen)
    );
    let job = posted_job(&seen).expect("the call runs");
    assert_eq!(pod_labels(&job)["kubeclaw.io/task-scope"], root.to_string());
}

#[tokio::test]
async fn a_policy_create_failure_starts_no_job_and_no_secret() {
    let _g = COUNTERS.lock().await;
    let t = tool();
    let (claim, _) = cidr_scope();
    let profiles = profiles_for(&t.name, &t.image);
    for (status, background) in [(500, false), (500, true), (403, false)] {
        let before = refused_count(ScopedRefusal::PolicyFailed);
        let (client, seen) = api(status);
        let r = gated(egress_runner(client, &profiles));
        let want = JobResult::Error {
            exit_code: 1,
            stderr_tail: crate::turn::SCOPE_POLICY_FAILED_REFUSAL.to_string(),
        };
        assert_eq!(
            crate::turn::SCOPE_POLICY_FAILED_REFUSAL,
            "The task's network rules could not be applied, so the tool was not started."
        );
        if background {
            let mut req = start_req();
            req.tool = t.clone();
            req.inv = invocation(claim.clone());
            match r.start_background(&req).await.unwrap() {
                StartOutcome::Failed(got) => assert_eq!(got, want),
                other => panic!("expected a failed start, got {other:?}"),
            }
        } else {
            assert_eq!(
                r.attempt(&t, &invocation(claim.clone()), &who(), &[], None, None)
                    .await
                    .unwrap(),
                want
            );
        }
        assert!(
            posted_job(&seen).is_none() && !touched_secrets(&seen),
            "status={status} bg={background}: {:?}",
            order(&seen)
        );
        assert!(
            order(&seen).iter().all(|l| l.ends_with("networkpolicies")),
            "only policy requests: {:?}",
            order(&seen)
        );
        assert_eq!(
            refused_count(ScopedRefusal::PolicyFailed),
            before + 1,
            "status={status} bg={background}"
        );
    }
}

#[tokio::test]
async fn a_policy_failure_on_a_sandbox_row_carries_the_same_text() {
    let _g = COUNTERS.lock().await;
    let t = sandbox_tool(SandboxNetwork::Profile);
    let (claim, _) = cidr_scope();
    let (client, seen) = api(500);
    let r = gated(egress_runner(
        client,
        &profiles_for(&t.sandbox.as_ref().unwrap().egress_name, &t.image),
    ));
    match r
        .attempt(&t, &invocation(claim), &who(), &[], None, None)
        .await
        .unwrap()
    {
        JobResult::Error { stderr_tail, .. } => {
            assert_eq!(stderr_tail, crate::turn::SCOPE_POLICY_FAILED_REFUSAL)
        }
        other => panic!("{other:?}"),
    }
    assert!(posted_job(&seen).is_none() && !touched_secrets(&seen));
}

#[tokio::test]
async fn a_target_inside_a_deny_range_refuses_with_the_no_longer_fits_text() {
    let _g = COUNTERS.lock().await;
    let t = tool();
    // inside the built-in link-local range
    let (claim, _) = scoped(json!([{"cidr": "169.254.169.0/24", "ports": [80]}]));
    let profiles = profiles_for(&t.name, &t.image);
    for background in [false, true] {
        let before = refused_count(ScopedRefusal::TargetDenied);
        let policy_before = refused_count(ScopedRefusal::PolicyFailed);
        let (client, seen) = api(201);
        let r = gated(egress_runner(client, &profiles));
        let want = JobResult::Error {
            exit_code: 1,
            stderr_tail: crate::turn::SCOPE_TARGET_DENIED_REFUSAL.to_string(),
        };
        assert_eq!(crate::turn::SCOPE_TARGET_DENIED_REFUSAL, "The task's target scope no longer fits the operator's network rules; the tool was not started.");
        if background {
            let mut req = start_req();
            req.tool = t.clone();
            req.inv = invocation(claim.clone());
            assert!(
                matches!(r.start_background(&req).await.unwrap(), StartOutcome::Failed(got) if got == want)
            );
        } else {
            assert_eq!(
                r.attempt(&t, &invocation(claim.clone()), &who(), &[], None, None)
                    .await
                    .unwrap(),
                want
            );
        }
        assert!(
            seen.lock().unwrap().is_empty(),
            "no request at all (bg={background})"
        );
        assert_eq!(
            refused_count(ScopedRefusal::TargetDenied),
            before + 1,
            "bg={background}"
        );
        assert_eq!(
            refused_count(ScopedRefusal::PolicyFailed),
            policy_before,
            "bg={background}"
        );
    }
}

#[tokio::test]
async fn a_call_outside_the_allow_list_is_refused_before_any_policy() {
    let _g = COUNTERS.lock().await;
    let t = tool();
    let (claim, _) = cidr_scope();
    let profiles = profiles_for(&t.name, &t.image);
    let want = JobResult::Error {
        exit_code: 1,
        stderr_tail: crate::turn::SCOPE_TARGET_DENIED_REFUSAL.to_string(),
    };
    // An empty list, a neighbouring range and a narrower range cover nothing of the target.
    for allow in [&[][..], &["198.51.101.0/24"][..], &["198.51.100.0/25"][..]] {
        for background in [false, true] {
            let before = refused_count(ScopedRefusal::TargetDenied);
            let policy_before = refused_count(ScopedRefusal::PolicyFailed);
            let (client, seen) = api(201);
            let r = gated_allowing(egress_runner(client, &profiles), allow);
            if background {
                let mut req = start_req();
                req.tool = t.clone();
                req.inv = invocation(claim.clone());
                assert!(
                    matches!(r.start_background(&req).await.unwrap(), StartOutcome::Failed(got) if got == want),
                    "{allow:?}"
                );
            } else {
                assert_eq!(
                    r.attempt(&t, &invocation(claim.clone()), &who(), &[], None, None)
                        .await
                        .unwrap(),
                    want,
                    "{allow:?}"
                );
            }
            assert!(
                seen.lock().unwrap().is_empty(),
                "no policy request ({allow:?}, bg={background})"
            );
            assert_eq!(
                refused_count(ScopedRefusal::TargetDenied),
                before + 1,
                "{allow:?}"
            );
            assert_eq!(
                refused_count(ScopedRefusal::PolicyFailed),
                policy_before,
                "{allow:?}"
            );
        }
    }
    // Control: with the range listed the call ensures the policy and starts the Job.
    let (client, seen) = api(201);
    let r = gated_allowing(egress_runner(client, &profiles), &["198.51.100.0/24"]);
    let _ = r
        .attempt(&t, &invocation(claim.clone()), &who(), &[], None, None)
        .await;
    assert!(
        order(&seen).iter().any(|o| o == "POST networkpolicies"),
        "{:?}",
        order(&seen)
    );
}

#[tokio::test]
async fn egress_for_scope_with_the_gate_off_still_refuses_with_the_typed_error() {
    let _g = COUNTERS.lock().await;
    let t = tool();
    let (claim, _) = cidr_scope();
    let (client, seen) = api(201);
    let r = egress_runner(client, &profiles_for(&t.name, &t.image));
    let e = r
        .egress_for_scope(&r.egress_snapshot(), &t, &claim, None)
        .await
        .unwrap_err();
    assert!(matches!(e, super::egress::EgressRefusal::GateOff(_)), "{e}");
    assert!(
        seen.lock().unwrap().is_empty(),
        "the gate is checked before anything is sent"
    );
    // and the runner path refuses the call without creating anything, counting nothing (the turn layer counts the profile refusal)
    let res = r
        .attempt(&t, &invocation(claim), &who(), &[], None, None)
        .await
        .unwrap();
    assert!(matches!(res, JobResult::Error { .. }));
    assert!(seen.lock().unwrap().is_empty());
}

// ---- warm pods ----

fn warm_spec(t: &ToolManifestRow, scope: kubeclaw_broker::ScopeClaim) -> crate::jobs::WarmPodSpec {
    crate::jobs::WarmPodSpec {
        pod_name: "kc-warm-1".into(),
        warm_id: uuid::Uuid::from_u128(7),
        tool: t.clone(),
        lifetime: std::time::Duration::from_secs(3600),
        work: crate::jobs::WorkSource::EmptyDir,
        mounts: Vec::new(),
        scope,
        egress_admitted: None,
    }
}

/// An apiserver that accepts policies and pods; `policy_status` answers a policy POST.
fn warm_api(policy_status: u16) -> (kube::Client, Seen) {
    route_client(move |m, p, _| match (m, path_of(p)) {
        ("POST", p) if p.ends_with("/networkpolicies") && policy_status == 201 => {
            (201, "{}".to_string())
        }
        ("POST", p) if p.ends_with("/networkpolicies") => {
            (policy_status, status_json(policy_status))
        }
        ("POST", p) if p.ends_with("/pods") => {
            (201, json!({"metadata": {"name": "kc-warm-1"}}).to_string())
        }
        _ => (404, status_json(404)),
    })
}

fn posted_pod(seen: &Seen) -> Option<Value> {
    seen.lock()
        .unwrap()
        .iter()
        .find(|(m, p, _)| m == "POST" && path_of(p).ends_with("/pods"))
        .map(|(_, _, b)| serde_json::from_slice(b).unwrap())
}

/// A task-scoped warm pod carries `workload=true` and the task-scope label of the root (the dns label only for a cluster-dns profile),
/// never the egress-profile label, and its policy is ensured before the pod is created.
#[tokio::test]
async fn a_scoped_task_warm_pod_carries_the_task_scope_label_and_not_the_profile_label() {
    let _g = COUNTERS.lock().await;
    let t = sandbox_tool(SandboxNetwork::Profile);
    let (claim, root) = cidr_scope();
    let (client, seen) = warm_api(201);
    let r = gated(egress_runner(
        client,
        &profiles_for(&t.sandbox.as_ref().unwrap().egress_name, &t.image),
    ));
    r.warm_start(&warm_spec(&t, claim)).await.unwrap();
    assert_eq!(
        order(&seen).first().map(String::as_str),
        Some("POST networkpolicies"),
        "{:?}",
        order(&seen)
    );
    let pod = posted_pod(&seen).expect("the pod is created");
    let labels = &pod["metadata"]["labels"];
    assert_eq!(labels["kubeclaw.io/workload"], "true");
    assert_eq!(labels["kubeclaw.io/task-scope"], root.to_string());
    assert!(
        labels.get("kubeclaw.io/egress-profile").is_none(),
        "{labels}"
    );
    assert_eq!(labels["kubeclaw.io/warm"], "true");
}

/// An unscoped warm profile pod keeps the profile label, no task-scope label and no policy request.
#[tokio::test]
async fn an_unscoped_warm_profile_pod_keeps_its_labels() {
    let _g = COUNTERS.lock().await;
    let t = sandbox_tool(SandboxNetwork::Profile);
    let (client, seen) = warm_api(201);
    let r = gated(egress_runner(
        client,
        &profiles_for(&t.sandbox.as_ref().unwrap().egress_name, &t.image),
    ));
    // unscoped: golden for the pre-scope warm pod labels
    r.warm_start(&warm_spec(&t, kubeclaw_broker::ScopeClaim::Unscoped))
        .await
        .unwrap();
    assert_eq!(order(&seen), vec!["POST pods"]);
    let pod = posted_pod(&seen).unwrap();
    let labels = &pod["metadata"]["labels"];
    assert_eq!(labels["kubeclaw.io/workload"], "true");
    assert!(labels["kubeclaw.io/egress-profile"].is_string(), "{labels}");
    assert!(labels.get("kubeclaw.io/task-scope").is_none(), "{labels}");
}

/// A policy failure (a 500 or a 403 on the policy POST) starts no warm pod; the error maps to the fixed text and counts once.
#[tokio::test]
async fn a_policy_failure_starts_no_warm_pod() {
    let _g = COUNTERS.lock().await;
    let t = sandbox_tool(SandboxNetwork::Profile);
    let (claim, _) = cidr_scope();
    let profiles = profiles_for(&t.sandbox.as_ref().unwrap().egress_name, &t.image);
    for status in [500, 403] {
        let before = refused_count(ScopedRefusal::PolicyFailed);
        let (client, seen) = warm_api(status);
        let r = gated(egress_runner(client, &profiles));
        let e = r
            .warm_start(&warm_spec(&t, claim.clone()))
            .await
            .unwrap_err();
        assert!(posted_pod(&seen).is_none(), "status={status}: no pod");
        assert!(
            !crate::jobs::k8s::warm_forbidden(&e),
            "a policy 403 is not the warm-sandboxes 403: {e:#}"
        );
        assert_eq!(
            crate::jobs::k8s::warm_scope_refusal(&e),
            Some(crate::turn::SCOPE_POLICY_FAILED_REFUSAL)
        );
        assert_eq!(
            refused_count(ScopedRefusal::PolicyFailed),
            before + 1,
            "status={status}"
        );
    }
}

/// A target inside a deny range starts no warm pod and sends no request at all.
#[tokio::test]
async fn a_denied_target_starts_no_warm_pod() {
    let _g = COUNTERS.lock().await;
    let t = sandbox_tool(SandboxNetwork::Profile);
    let (claim, _) = scoped(json!([{"cidr": "169.254.169.0/24", "ports": [80]}]));
    let before = refused_count(ScopedRefusal::TargetDenied);
    let (client, seen) = warm_api(201);
    let r = gated(egress_runner(
        client,
        &profiles_for(&t.sandbox.as_ref().unwrap().egress_name, &t.image),
    ));
    let e = r.warm_start(&warm_spec(&t, claim)).await.unwrap_err();
    assert!(seen.lock().unwrap().is_empty(), "{:?}", order(&seen));
    assert_eq!(
        crate::jobs::k8s::warm_scope_refusal(&e),
        Some(crate::turn::SCOPE_TARGET_DENIED_REFUSAL)
    );
    assert_eq!(refused_count(ScopedRefusal::TargetDenied), before + 1);
}

#[tokio::test]
async fn a_target_outside_the_allow_list_starts_no_warm_pod() {
    let _g = COUNTERS.lock().await;
    let t = sandbox_tool(SandboxNetwork::Profile);
    let (claim, _) = cidr_scope();
    let before = refused_count(ScopedRefusal::TargetDenied);
    let (client, seen) = warm_api(201);
    let r = gated_allowing(
        egress_runner(
            client,
            &profiles_for(&t.sandbox.as_ref().unwrap().egress_name, &t.image),
        ),
        &[],
    );
    let e = r.warm_start(&warm_spec(&t, claim)).await.unwrap_err();
    assert!(seen.lock().unwrap().is_empty(), "{:?}", order(&seen));
    assert_eq!(
        crate::jobs::k8s::warm_scope_refusal(&e),
        Some(crate::turn::SCOPE_TARGET_DENIED_REFUSAL)
    );
    assert_eq!(refused_count(ScopedRefusal::TargetDenied), before + 1);
}

/// With the gate off, a scoped warm profile pod is refused by the runner too (the turn layer normally refuses first); nothing is
/// sent, nothing is counted, and the error is not a scoped refusal of the network rules.
#[tokio::test]
async fn a_gate_off_scoped_warm_profile_start_creates_nothing() {
    let _g = COUNTERS.lock().await;
    let t = sandbox_tool(SandboxNetwork::Profile);
    let (claim, _) = cidr_scope();
    let (client, seen) = warm_api(201);
    let r = egress_runner(
        client,
        &profiles_for(&t.sandbox.as_ref().unwrap().egress_name, &t.image),
    );
    let e = r.warm_start(&warm_spec(&t, claim)).await.unwrap_err();
    assert!(seen.lock().unwrap().is_empty());
    assert!(crate::jobs::k8s::warm_scope_refusal(&e).is_none(), "{e:#}");
}

/// A policy POST that never answers is cut by the call timeout and refused as a policy failure; nothing else is sent.
#[tokio::test(start_paused = true)]
async fn a_hanging_policy_post_is_a_policy_failure() {
    let _g = COUNTERS.lock().await;
    let t = tool();
    let (claim, _) = cidr_scope();
    let seen: Seen = Seen::default();
    let seen_svc = seen.clone();
    let svc = tower::service_fn(move |req: http::Request<kube::client::Body>| {
        let seen = seen_svc.clone();
        async move {
            seen.lock().unwrap().push((
                req.method().to_string(),
                req.uri().path().to_string(),
                Default::default(),
            ));
            std::future::pending::<
                Result<
                    http::Response<http_body_util::Full<bytes::Bytes>>,
                    std::convert::Infallible,
                >,
            >()
            .await
        }
    });
    let client = kube::Client::new(svc, "kubeclaw".to_string());
    let r = gated(egress_runner(client, &profiles_for(&t.name, &t.image)));
    let before = refused_count(ScopedRefusal::PolicyFailed);
    let e = r
        .egress_for_scope(&r.egress_snapshot(), &t, &claim, None)
        .await
        .unwrap_err();
    assert!(
        matches!(e, super::egress::EgressRefusal::PolicyFailed),
        "{e}"
    );
    assert_eq!(order(&seen), vec!["POST networkpolicies"]);
    // and the runner path maps it to the fixed text and counts it once
    match r
        .attempt(&t, &invocation(claim), &who(), &[], None, None)
        .await
        .unwrap()
    {
        JobResult::Error { stderr_tail, .. } => {
            assert_eq!(stderr_tail, crate::turn::SCOPE_POLICY_FAILED_REFUSAL)
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(refused_count(ScopedRefusal::PolicyFailed), before + 1);
    assert!(posted_job(&seen).is_none() && !touched_secrets(&seen));
}
