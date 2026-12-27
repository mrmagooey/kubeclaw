//! The policy sweep through the real runner against a scripted apiserver: the delete guards live in the runner, so a test of the sweep
//! over the fake runner's own (silent) answer would prove nothing about them.

use super::background::background_tests::{path_of, route_client, runner, status_json, Seen};
use super::scope_policy::{ANNOTATION_HASH, LABEL_MANAGED_BY, LABEL_SCOPE, LABEL_SCOPE_POLICY};
use crate::task::scope_policy_sweep::sweep_policies;
use serde_json::{json, Value};
use uuid::Uuid;

fn np(name: &str, root: Uuid, managed: bool) -> Value {
    np_labelled(name, root, managed)
}

/// An object named for one root (in `name`) whose task-scope label names `root`.
fn np_labelled(name: &str, root: Uuid, managed: bool) -> Value {
    let mut labels = json!({LABEL_SCOPE: root.to_string(), LABEL_SCOPE_POLICY: "egress"});
    if managed {
        labels[LABEL_MANAGED_BY] = json!("kubeclaw");
    }
    json!({
        "apiVersion": "networking.k8s.io/v1", "kind": "NetworkPolicy",
        "metadata": {"name": name, "uid": format!("uid-{name}"), "labels": labels, "annotations": {ANNOTATION_HASH: "old"}},
        "spec": {"podSelector": {}}
    })
}

/// An apiserver holding `objects`: the list returns them all (it ignores the label selector, like a hostile or misconfigured server
/// could), a GET returns the one asked for, a DELETE answers 200.
fn api(objects: Vec<Value>) -> (kube::Client, Seen) {
    route_client(move |m, p, _| {
        let path = path_of(p).to_string();
        let name = path.rsplit('/').next().unwrap().to_string();
        match (m, name.as_str()) {
            ("GET", "networkpolicies") => (
                200,
                json!({"apiVersion": "networking.k8s.io/v1", "kind": "NetworkPolicyList", "metadata": {}, "items": objects})
                    .to_string(),
            ),
            ("GET", _) => match objects.iter().find(|o| o["metadata"]["name"] == name.as_str()) {
                Some(o) => (200, o.to_string()),
                None => (404, status_json(404)),
            },
            ("DELETE", _) => (200, json!({"kind": "Status", "apiVersion": "v1", "status": "Success"}).to_string()),
            _ => (500, status_json(500)),
        }
    })
}

fn deletes(seen: &Seen) -> Vec<String> {
    seen.lock()
        .unwrap()
        .iter()
        .filter(|(m, _, _)| m == "DELETE")
        .map(|(_, p, _)| path_of(p).rsplit('/').next().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn the_sweep_deletes_a_managed_policy_and_leaves_an_unmanaged_one_with_a_task_name_alone() {
    let _g = crate::target_scope_metrics::COUNTERS.lock().await;
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (managed, foreign) = (Uuid::new_v4(), Uuid::new_v4());
    let (client, seen) = api(vec![
        np(&format!("kc-task-{managed}"), managed, true),
        // Same name shape and task-scope label, but not labelled managed-by=kubeclaw: not ours, whoever made it.
        np(&format!("kc-task-{foreign}"), foreign, false),
    ]);
    let report = sweep_policies(&runner(client), &pool, &[], &[], &Default::default())
        .await
        .unwrap();
    assert_eq!(
        deletes(&seen),
        vec![format!("kc-task-{managed}")],
        "only the managed policy of the ended root is deleted; the runner refuses the other before any DELETE"
    );
    // The sweep believes it deleted both (the runner answers Ok for an object it leaves alone); what matters is the wire.
    assert_eq!(report.deleted, 2);
}

/// Managed-by is present but the task-scope label disagrees with the root in the name: the sweep sends no DELETE for it, whatever the
/// runner's own guard would say (the list ignores the selector, like a hostile or misconfigured server could).
#[tokio::test]
async fn the_sweep_never_deletes_a_managed_object_whose_scope_label_disagrees_with_its_name() {
    let _g = crate::target_scope_metrics::COUNTERS.lock().await;
    let (pool, _g2) = kubeclaw_test_support::fresh_db().await;
    let (named, labelled) = (Uuid::new_v4(), Uuid::new_v4());
    let (client, seen) = api(vec![np_labelled(
        &format!("kc-task-{named}"),
        labelled,
        true,
    )]);
    let report = sweep_policies(&runner(client), &pool, &[], &[], &Default::default())
        .await
        .unwrap();
    assert!(deletes(&seen).is_empty(), "{:?}", deletes(&seen));
    assert_eq!(report.deleted, 0);
}
