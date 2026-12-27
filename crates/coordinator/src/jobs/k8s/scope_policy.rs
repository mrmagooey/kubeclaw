//! The pure per-task NetworkPolicy builder (docs/specs/2026-12-24-v2-task-target-scope.md
//! 6.9, TS33 to TS36): a target scope, the deny ranges and the dns flag in, the policy
//! objects and their hash out. No API calls and no clock: the same inputs always build the
//! same objects, so the ensure step can compare hashes instead of objects.

use ipnet::IpNet;
use k8s_openapi::api::networking::v1::{
    IPBlock, NetworkPolicy, NetworkPolicyEgressRule, NetworkPolicyPeer, NetworkPolicyPort,
    NetworkPolicySpec,
};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{LabelSelector, ObjectMeta};
use k8s_openapi::apimachinery::pkg::util::intstr::IntOrString;
use kubeclaw_broker::scope::{PortSet, TargetKind};
use kubeclaw_broker::TargetScope;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use uuid::Uuid;

/// Version of the policy shape. It is part of the hash, so changing what `build` emits for the
/// same inputs means bumping it, and every existing policy is then replaced by the next ensure
/// or sweep.
pub const FORMAT_VERSION: u32 = 1;

pub const LABEL_MANAGED_BY: &str = "app.kubernetes.io/managed-by";
pub const LABEL_SCOPE: &str = "kubeclaw.io/task-scope";
pub const LABEL_SCOPE_POLICY: &str = "kubeclaw.io/task-scope-policy";
pub const LABEL_SCOPE_DNS: &str = "kubeclaw.io/task-scope-dns";
pub const ANNOTATION_HASH: &str = "kubeclaw.io/scope-hash";

/// A `cidr` target that is equal to, or inside, a deny range. `index` is the 1-based
/// position of the target in the scope's canonical (sorted) target order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetInsideDeny {
    pub index: usize,
    pub target: IpNet,
    pub deny: IpNet,
}

impl std::fmt::Display for TargetInsideDeny {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "targets[{}] {} is inside the denied range {}",
            self.index, self.target, self.deny
        )
    }
}

impl std::error::Error for TargetInsideDeny {}

/// A `cidr` target that no allow-list entry contains. `index` is the 1-based position of the target in the scope's canonical
/// (sorted) target order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetNotAllowed {
    pub index: usize,
    pub target: IpNet,
}

impl std::fmt::Display for TargetNotAllowed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "targets[{}] {} is not inside a range the operator allows",
            self.index, self.target
        )
    }
}

impl std::error::Error for TargetNotAllowed {}

/// Why the operator's ranges refuse a scope: a target inside a deny range, or a target outside the allow-list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetRefused {
    Denied(TargetInsideDeny),
    NotAllowed(TargetNotAllowed),
}

impl std::fmt::Display for TargetRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Denied(d) => d.fmt(f),
            Self::NotAllowed(n) => n.fmt(f),
        }
    }
}

impl std::error::Error for TargetRefused {}

/// The objects one root needs. `egress` is `None` for a scope with no `cidr` target (a host-only
/// scope: the pod is broker-only), `dns` is `Some` only when the pod asked for cluster DNS.
/// `hash` covers the scope, the deny ranges and `FORMAT_VERSION`, not the dns flag: a cache or an
/// existence check must key on `(root, hash, dns.is_some())` (see `ensure_key`).
#[derive(Debug, Clone, PartialEq)]
pub struct PolicySet {
    pub egress: Option<NetworkPolicy>,
    pub dns: Option<NetworkPolicy>,
    pub hash: String,
}

impl PolicySet {
    /// What the ensure cache keys on besides the root: the hash and whether a DNS policy is built.
    pub fn ensure_key(&self) -> (&str, bool) {
        (&self.hash, self.dns.is_some())
    }
}

/// The inverse of `policy_names`: the root and whether it is the dns policy, for exactly `kc-task-<uuid>` and
/// `kc-task-<uuid>-dns` with a canonical (lowercase, hyphenated) uuid; anything else is `None`.
pub fn parse_policy_name(name: &str) -> Option<(Uuid, bool)> {
    let rest = name.strip_prefix("kc-task-")?;
    let (id, dns) = match rest.strip_suffix("-dns") {
        Some(id) => (id, true),
        None => (rest, false),
    };
    let root = Uuid::parse_str(id).ok()?;
    (root.to_string() == id).then_some((root, dns))
}

/// `(kc-task-<root>, kc-task-<root>-dns)`.
pub fn policy_names(root: Uuid) -> (String, String) {
    let main = format!("kc-task-{root}");
    let dns = format!("{main}-dns");
    (main, dns)
}

/// The labels a scoped pod carries instead of the egress-profile label. The caller adds
/// `kubeclaw.io/workload: "true"` as for any pod.
pub fn pod_labels(root: Uuid, dns_cluster: bool) -> Vec<(&'static str, String)> {
    let mut labels = vec![(LABEL_SCOPE, root.to_string())];
    if dns_cluster {
        labels.push((LABEL_SCOPE_DNS, "cluster".to_string()));
    }
    labels
}

/// The deny ranges as network addresses, sorted and deduplicated. `build` computes this once and hands it to the helpers.
fn sorted_deny(deny: &[IpNet]) -> Vec<IpNet> {
    let mut v: Vec<IpNet> = deny.iter().map(IpNet::trunc).collect();
    v.sort();
    v.dedup();
    v
}

/// SHA-256 hex of the canonical scope, the sorted and deduplicated deny ranges and the format
/// version.
pub fn scope_hash(scope: &TargetScope, deny: &[IpNet]) -> String {
    hash_sorted(scope, &sorted_deny(deny))
}

fn hash_sorted(scope: &TargetScope, sorted: &[IpNet]) -> String {
    let mut h = Sha256::new();
    h.update(format!("kubeclaw-task-scope-policy/v{FORMAT_VERSION}\n"));
    h.update(scope.canonical_string().as_bytes());
    for d in sorted {
        h.update(format!("\n{d}"));
    }
    hex::encode(h.finalize())
}

/// Refuses a `cidr` target equal to or inside a deny range. A wider deny range is no
/// refusal: it is not strictly inside the target, so the call would dial the part outside it.
/// Whatever is not inside is handled by `build` as an `except`.
pub fn check_targets(scope: &TargetScope, deny: &[IpNet]) -> Result<(), TargetInsideDeny> {
    check_sorted(scope, &sorted_deny(deny))
}

fn check_sorted(scope: &TargetScope, sorted: &[IpNet]) -> Result<(), TargetInsideDeny> {
    for (i, t) in scope.targets.iter().enumerate() {
        let TargetKind::Cidr(net) = &t.kind else {
            continue;
        };
        if let Some(d) = sorted.iter().find(|d| d.contains(net)) {
            return Err(TargetInsideDeny {
                index: i + 1,
                target: *net,
                deny: *d,
            });
        }
    }
    Ok(())
}

/// Refuses a `cidr` target that no allow-list entry equals or contains. An empty list refuses every `cidr` target; host and
/// wildcard targets are not checked. The list never enters the policy hash.
pub fn check_allowed(scope: &TargetScope, allow: &[IpNet]) -> Result<(), TargetNotAllowed> {
    for (i, t) in scope.targets.iter().enumerate() {
        let TargetKind::Cidr(net) = &t.kind else {
            continue;
        };
        if !allow.iter().any(|a| a.contains(net)) {
            return Err(TargetNotAllowed {
                index: i + 1,
                target: *net,
            });
        }
    }
    Ok(())
}

/// The deny check, then the allow check, without building.
pub fn check_ranges(
    scope: &TargetScope,
    deny: &[IpNet],
    allow: &[IpNet],
) -> Result<(), TargetRefused> {
    check_targets(scope, deny).map_err(TargetRefused::Denied)?;
    check_allowed(scope, allow).map_err(TargetRefused::NotAllowed)
}

fn labels(root: Uuid, kind: &str) -> BTreeMap<String, String> {
    BTreeMap::from([
        (LABEL_MANAGED_BY.to_string(), "kubeclaw".to_string()),
        (LABEL_SCOPE.to_string(), root.to_string()),
        (LABEL_SCOPE_POLICY.to_string(), kind.to_string()),
    ])
}

fn meta(name: String, root: Uuid, kind: &str, hash: &str) -> ObjectMeta {
    ObjectMeta {
        name: Some(name),
        labels: Some(labels(root, kind)),
        annotations: Some(BTreeMap::from([(
            ANNOTATION_HASH.to_string(),
            hash.to_string(),
        )])),
        ..Default::default()
    }
}

fn tcp_ports(ports: &PortSet) -> Vec<NetworkPolicyPort> {
    ports
        .ranges()
        .iter()
        .map(|&(a, b)| NetworkPolicyPort {
            protocol: Some("TCP".to_string()),
            port: Some(IntOrString::Int(i32::from(a))),
            end_port: (a != b).then_some(i32::from(b)),
        })
        .collect()
}

/// The deny ranges strictly inside `target`, same family, sorted.
fn excepts(target: &IpNet, sorted: &[IpNet]) -> Vec<String> {
    sorted
        .iter()
        .filter(|d| d.prefix_len() > target.prefix_len() && target.contains(*d))
        .map(|d| d.to_string())
        .collect()
}

fn egress_policy(
    root: Uuid,
    scope: &TargetScope,
    sorted: &[IpNet],
    hash: &str,
) -> Option<NetworkPolicy> {
    let rules: Vec<NetworkPolicyEgressRule> = scope
        .targets
        .iter()
        .filter_map(|t| match &t.kind {
            TargetKind::Cidr(net) => Some((net, &t.ports)),
            _ => None,
        })
        .map(|(net, ports)| {
            let except = excepts(net, sorted);
            NetworkPolicyEgressRule {
                to: Some(vec![NetworkPolicyPeer {
                    ip_block: Some(IPBlock {
                        cidr: net.to_string(),
                        except: (!except.is_empty()).then_some(except),
                    }),
                    ..Default::default()
                }]),
                ports: Some(tcp_ports(ports)),
            }
        })
        .collect();
    if rules.is_empty() {
        return None;
    }
    Some(NetworkPolicy {
        metadata: meta(policy_names(root).0, root, "egress", hash),
        spec: Some(NetworkPolicySpec {
            pod_selector: LabelSelector {
                match_labels: Some(BTreeMap::from([(
                    LABEL_SCOPE.to_string(),
                    root.to_string(),
                )])),
                ..Default::default()
            },
            policy_types: Some(vec!["Egress".to_string()]),
            egress: Some(rules),
            ..Default::default()
        }),
    })
}

fn dns_policy(root: Uuid, hash: &str) -> NetworkPolicy {
    let port = |proto: &str| NetworkPolicyPort {
        protocol: Some(proto.to_string()),
        port: Some(IntOrString::Int(53)),
        end_port: None,
    };
    NetworkPolicy {
        metadata: meta(policy_names(root).1, root, "dns", hash),
        spec: Some(NetworkPolicySpec {
            pod_selector: LabelSelector {
                match_labels: Some(BTreeMap::from([
                    (LABEL_SCOPE.to_string(), root.to_string()),
                    (LABEL_SCOPE_DNS.to_string(), "cluster".to_string()),
                ])),
                ..Default::default()
            },
            policy_types: Some(vec!["Egress".to_string()]),
            egress: Some(vec![NetworkPolicyEgressRule {
                to: Some(vec![NetworkPolicyPeer {
                    namespace_selector: Some(LabelSelector {
                        match_labels: Some(BTreeMap::from([(
                            "kubernetes.io/metadata.name".to_string(),
                            "kube-system".to_string(),
                        )])),
                        ..Default::default()
                    }),
                    pod_selector: Some(LabelSelector {
                        match_labels: Some(BTreeMap::from([(
                            "k8s-app".to_string(),
                            "kube-dns".to_string(),
                        )])),
                        ..Default::default()
                    }),
                    ..Default::default()
                }]),
                ports: Some(vec![port("UDP"), port("TCP")]),
            }]),
            ..Default::default()
        }),
    }
}

/// Builds the policies of one root. Refuses a target inside a deny range (`check_targets`), then a target outside the allow-list
/// (`check_allowed`); the allow-list is not part of the hash.
/// A host-only scope has no main policy; `dns_cluster` still builds the DNS policy.
pub fn build(
    root: Uuid,
    scope: &TargetScope,
    deny: &[IpNet],
    allow: &[IpNet],
    dns_cluster: bool,
) -> Result<PolicySet, TargetRefused> {
    let sorted = sorted_deny(deny);
    check_sorted(scope, &sorted).map_err(TargetRefused::Denied)?;
    check_allowed(scope, allow).map_err(TargetRefused::NotAllowed)?;
    let hash = hash_sorted(scope, &sorted);
    Ok(PolicySet {
        egress: egress_policy(root, scope, &sorted, &hash),
        dns: dns_cluster.then(|| dns_policy(root, &hash)),
        hash,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    const ROOT: Uuid = Uuid::from_u128(0x1234);

    fn scope(targets: Value) -> TargetScope {
        TargetScope::parse(&json!({ "targets": targets })).expect("valid scope")
    }

    fn nets(v: &[&str]) -> Vec<IpNet> {
        v.iter().map(|s| s.parse().unwrap()).collect()
    }

    fn egress_json(set: &PolicySet) -> Value {
        serde_json::to_value(set.egress.as_ref().expect("egress policy")).unwrap()
    }

    fn built(s: &TargetScope, deny: &[&str], dns: bool) -> PolicySet {
        build(ROOT, s, &nets(deny), &everything(), dns).expect("builds")
    }

    /// An allow-list that admits any target.
    fn everything() -> Vec<IpNet> {
        nets(&["0.0.0.0/0", "::/0"])
    }

    fn denied(r: TargetRefused) -> TargetInsideDeny {
        match r {
            TargetRefused::Denied(d) => d,
            TargetRefused::NotAllowed(n) => panic!("expected a deny refusal, got {n}"),
        }
    }

    #[test]
    fn cidr_target_becomes_an_ipblock_with_tcp_ports() {
        let s = scope(json!([{"cidr": "10.20.30.0/24", "ports": [22, 443]}]));
        let j = egress_json(&built(&s, &["169.254.0.0/16"], false));
        assert_eq!(j["spec"]["policyTypes"], json!(["Egress"]));
        assert_eq!(
            j["spec"]["egress"],
            json!([{
                "to": [{"ipBlock": {"cidr": "10.20.30.0/24"}}],
                "ports": [{"protocol": "TCP", "port": 22}, {"protocol": "TCP", "port": 443}]
            }])
        );
        assert_eq!(
            j["spec"]["podSelector"]["matchLabels"],
            json!({LABEL_SCOPE: ROOT.to_string()})
        );
    }

    #[test]
    fn port_ranges_use_end_port() {
        let s = scope(json!([{"cidr": "10.0.0.0/24", "ports": [22, "8000-8100"]}]));
        let j = egress_json(&built(&s, &[], false));
        assert_eq!(
            j["spec"]["egress"][0]["ports"],
            json!([
                {"protocol": "TCP", "port": 22},
                {"protocol": "TCP", "port": 8000, "endPort": 8100}
            ])
        );
    }

    #[test]
    fn default_ports_are_80_and_443() {
        let s = scope(json!([{"cidr": "10.0.0.0/24"}]));
        let j = egress_json(&built(&s, &[], false));
        assert_eq!(
            j["spec"]["egress"][0]["ports"],
            json!([{"protocol": "TCP", "port": 80}, {"protocol": "TCP", "port": 443}])
        );
    }

    #[test]
    fn strictly_contained_deny_ranges_become_excepts() {
        let s = scope(json!([{"cidr": "10.20.30.0/24", "ports": [22]}]));
        let deny = [
            "10.20.30.128/25",
            "10.20.30.0/26",
            "10.20.30.128/25",
            "192.168.0.0/16",
        ];
        let j = egress_json(&built(&s, &deny, false));
        // Sorted; the unrelated range is not an except; duplicates collapse.
        assert_eq!(
            j["spec"]["egress"][0]["to"][0]["ipBlock"],
            json!({"cidr": "10.20.30.0/24", "except": ["10.20.30.0/26", "10.20.30.128/25"]})
        );
    }

    #[test]
    fn a_target_inside_a_deny_range_is_refused() {
        let s = scope(json!([{"host": "example.com"}, {"cidr": "10.20.30.0/24"}]));
        // The index is the position in the scope's canonical target order.
        let pos = 1 + s
            .targets
            .iter()
            .position(|t| matches!(t.kind, TargetKind::Cidr(_)))
            .unwrap();
        let eq =
            denied(build(ROOT, &s, &nets(&["10.20.30.0/24"]), &everything(), false).unwrap_err());
        assert_eq!(
            (eq.index, eq.target, eq.deny),
            (
                pos,
                "10.20.30.0/24".parse().unwrap(),
                "10.20.30.0/24".parse().unwrap()
            )
        );
        let inside =
            denied(build(ROOT, &s, &nets(&["10.20.0.0/16"]), &everything(), false).unwrap_err());
        assert_eq!(inside.deny, "10.20.0.0/16".parse::<IpNet>().unwrap());
        assert!(check_targets(&s, &nets(&["10.20.0.0/16"])).is_err());
        // A wider deny range than the target is a refusal too: the target is inside it.
        assert!(check_targets(&s, &nets(&["10.0.0.0/8"])).is_err());
        let builtin = scope(json!([{"cidr": "169.254.169.0/24"}]));
        let e = denied(
            build(
                ROOT,
                &builtin,
                &nets(&["169.254.0.0/16", "127.0.0.0/8"]),
                &everything(),
                false,
            )
            .unwrap_err(),
        );
        assert_eq!(e.index, 1);
        assert!(e.to_string().contains("169.254.0.0/16"));
        // A neighbour of the deny range is fine.
        assert!(check_targets(&s, &nets(&["10.21.0.0/16", "10.20.30.0/25"])).is_ok());
    }

    #[test]
    fn excepts_never_cross_families() {
        let s = scope(json!([{"cidr": "10.0.0.0/8"}, {"cidr": "2001:db8::/32"}]));
        let deny = ["10.1.0.0/16", "2001:db8:1::/48", "::1/128", "fe80::/10"];
        let j = egress_json(&built(&s, &deny, false));
        let rules = j["spec"]["egress"].as_array().unwrap();
        let by = |cidr: &str| {
            rules
                .iter()
                .find(|r| r["to"][0]["ipBlock"]["cidr"] == cidr)
                .unwrap()["to"][0]["ipBlock"]
                .clone()
        };
        assert_eq!(
            by("10.0.0.0/8"),
            json!({"cidr": "10.0.0.0/8", "except": ["10.1.0.0/16"]})
        );
        assert_eq!(
            by("2001:db8::/32"),
            json!({"cidr": "2001:db8::/32", "except": ["2001:db8:1::/48"]})
        );
        // A family mismatch is no refusal either way.
        assert!(check_targets(&s, &nets(&["::/0"])).is_err());
        let v4 = scope(json!([{"cidr": "10.0.0.0/8"}]));
        assert!(check_targets(&v4, &nets(&["fe80::/10", "::1/128"])).is_ok());
    }

    #[test]
    fn a_scope_with_no_cidr_target_builds_no_egress_policy() {
        let s = scope(json!([{"host": "example.com"}, {"host": "*.example.org"}]));
        let a = built(&s, &["169.254.0.0/16"], false);
        assert!(a.egress.is_none() && a.dns.is_none());
        assert_eq!(a.hash.len(), 64);
        assert_eq!(a.hash, built(&s, &["169.254.0.0/16"], false).hash);
    }

    #[test]
    fn a_host_only_scope_with_dns_cluster_still_builds_the_dns_policy() {
        let s = scope(json!([{"host": "example.com"}]));
        let set = built(&s, &[], true);
        assert!(set.egress.is_none());
        assert!(set.dns.is_some());
    }

    #[test]
    fn dns_policy_shape() {
        let s = scope(json!([{"cidr": "10.0.0.0/24"}]));
        let set = built(&s, &["10.0.0.0/30"], true);
        let j = serde_json::to_value(set.dns.as_ref().unwrap()).unwrap();
        assert_eq!(
            j["spec"]["podSelector"]["matchLabels"],
            json!({LABEL_SCOPE: ROOT.to_string(), LABEL_SCOPE_DNS: "cluster"})
        );
        assert_eq!(j["spec"]["policyTypes"], json!(["Egress"]));
        assert_eq!(
            j["spec"]["egress"],
            json!([{
                "to": [{
                    "namespaceSelector": {"matchLabels": {"kubernetes.io/metadata.name": "kube-system"}},
                    "podSelector": {"matchLabels": {"k8s-app": "kube-dns"}}
                }],
                "ports": [{"protocol": "UDP", "port": 53}, {"protocol": "TCP", "port": 53}]
            }])
        );
        assert!(!j.to_string().contains("ipBlock") && !j.to_string().contains("except"));
        // Without the flag there is no DNS policy, and the main policy never mentions DNS.
        assert!(built(&s, &[], false).dns.is_none());
    }

    #[test]
    fn names_labels_and_annotation() {
        let s = scope(json!([{"cidr": "10.0.0.0/24"}]));
        let set = built(&s, &[], true);
        let (main, dns) = policy_names(ROOT);
        assert_eq!(main, format!("kc-task-{ROOT}"));
        assert_eq!(dns, format!("kc-task-{ROOT}-dns"));
        for (p, kind, name) in [
            (set.egress.as_ref().unwrap(), "egress", &main),
            (set.dns.as_ref().unwrap(), "dns", &dns),
        ] {
            let j = serde_json::to_value(p).unwrap();
            assert_eq!(j["metadata"]["name"], json!(name));
            assert_eq!(
                j["metadata"]["labels"],
                json!({
                    "app.kubernetes.io/managed-by": "kubeclaw",
                    "kubeclaw.io/task-scope": ROOT.to_string(),
                    "kubeclaw.io/task-scope-policy": kind
                })
            );
            assert_eq!(
                j["metadata"]["annotations"],
                json!({"kubeclaw.io/scope-hash": set.hash})
            );
        }
        assert_eq!(
            pod_labels(ROOT, false),
            vec![("kubeclaw.io/task-scope", ROOT.to_string())]
        );
        assert_eq!(
            pod_labels(ROOT, true),
            vec![
                ("kubeclaw.io/task-scope", ROOT.to_string()),
                ("kubeclaw.io/task-scope-dns", "cluster".to_string())
            ]
        );
    }

    #[test]
    fn hash_changes_with_the_scope_and_the_deny_ranges() {
        let a = scope(json!([{"cidr": "10.0.0.0/24"}]));
        let b = scope(json!([{"cidr": "10.0.0.0/24", "ports": [22]}]));
        let deny = nets(&["169.254.0.0/16"]);
        let base = scope_hash(&a, &deny);
        assert_ne!(base, scope_hash(&b, &deny));
        assert_ne!(
            base,
            scope_hash(&a, &nets(&["169.254.0.0/16", "10.9.0.0/16"]))
        );
        assert_ne!(base, scope_hash(&a, &[]));
        assert_eq!(base, scope_hash(&a, &deny));
    }

    #[test]
    fn hash_ignores_deny_order_and_duplicates() {
        let a = scope(json!([{"cidr": "10.0.0.0/24"}]));
        let one = scope_hash(&a, &nets(&["10.9.0.0/16", "169.254.0.0/16"]));
        let two = scope_hash(
            &a,
            &nets(&["169.254.0.0/16", "10.9.0.0/16", "169.254.0.0/16"]),
        );
        assert_eq!(one, two);
    }

    #[test]
    fn hash_ignores_target_order_through_the_canonical_form() {
        let a = scope(json!([{"cidr": "10.0.0.0/24"}, {"host": "example.com"}]));
        let b = scope(json!([{"host": "example.com"}, {"cidr": "10.0.0.0/24"}]));
        assert_eq!(scope_hash(&a, &[]), scope_hash(&b, &[]));
    }

    #[test]
    fn built_policy_is_a_pure_function_of_scope_and_config() {
        let s = scope(
            json!([{"cidr": "10.20.30.0/24", "ports": [22, "8000-8100"]}, {"cidr": "2001:db8::/32"}]),
        );
        let deny = ["10.20.30.128/25", "fe80::/10"];
        assert_eq!(built(&s, &deny, true), built(&s, &deny, true));
        assert_eq!(
            built(&s, &deny, true).ensure_key(),
            built(&s, &deny, true).ensure_key()
        );
    }

    #[test]
    fn the_ensure_key_tells_a_dns_build_from_a_plain_one() {
        let s = scope(json!([{"cidr": "10.0.0.0/24"}]));
        let plain = built(&s, &[], false);
        let with_dns = built(&s, &[], true);
        assert_eq!(plain.hash, with_dns.hash);
        assert_ne!(plain.ensure_key(), with_dns.ensure_key());
    }

    #[test]
    fn policy_never_emits_an_empty_rule_list() {
        let s = scope(json!([{"cidr": "10.0.0.0/24"}, {"cidr": "10.1.0.0/24", "ports": [22]}]));
        let j = egress_json(&built(&s, &["10.1.0.0/25"], false));
        for r in j["spec"]["egress"].as_array().unwrap() {
            assert!(!r["to"].as_array().unwrap().is_empty());
            assert!(!r["ports"].as_array().unwrap().is_empty());
            if let Some(e) = r["to"][0]["ipBlock"].get("except") {
                assert!(!e.as_array().unwrap().is_empty());
            }
        }
        assert!(j["spec"]["egress"][0]["to"][0]["ipBlock"]
            .get("except")
            .is_none());
        let host_only = scope(json!([{"host": "example.com"}]));
        assert!(built(&host_only, &[], false).egress.is_none());
    }

    #[test]
    fn a_deny_range_with_host_bits_is_treated_as_its_network() {
        let s = scope(json!([{"cidr": "10.20.30.0/24"}]));
        let loose = nets(&["10.20.30.7/24"]);
        assert_eq!(
            scope_hash(&s, &loose),
            scope_hash(&s, &nets(&["10.20.30.0/24"]))
        );
        assert!(check_targets(&s, &loose).is_err());
    }

    #[test]
    fn policy_names_round_trip_and_nothing_else_parses() {
        let (main, dns) = policy_names(ROOT);
        assert_eq!(parse_policy_name(&main), Some((ROOT, false)));
        assert_eq!(parse_policy_name(&dns), Some((ROOT, true)));
        for bad in [
            "kubeclaw-sandbox-deny",
            "kc-task-",
            "kc-task-not-a-uuid",
            "kc-task--dns",
            &format!("{main}-extra"),
            &format!("{}x", main),
            &main.to_uppercase(),
            &format!("kc-task-{}", ROOT.simple()),
            &format!("other-{ROOT}"),
        ] {
            assert_eq!(parse_policy_name(bad), None, "{bad}");
        }
    }

    #[test]
    fn check_allowed_table() {
        let s = scope(json!([{"cidr": "10.20.30.0/24"}]));
        // Equal, and inside a wider entry.
        assert!(check_allowed(&s, &nets(&["10.20.30.0/24"])).is_ok());
        assert!(check_allowed(&s, &nets(&["10.20.0.0/16"])).is_ok());
        // A target wider than every entry is refused.
        let wide = scope(json!([{"cidr": "10.0.0.0/8"}]));
        assert!(check_allowed(&wide, &nets(&["10.20.0.0/16"])).is_err());
        // An empty list refuses every cidr target, and only those.
        assert!(check_allowed(&s, &[]).is_err());
        let hosts = scope(json!([{"host": "example.com"}, {"host": "*.example.org"}]));
        assert!(check_allowed(&hosts, &[]).is_ok());
        // Families never match across.
        assert!(check_allowed(&s, &nets(&["::/0"])).is_err());
        let ipv6_scope = scope(json!([{"cidr": "2001:db8::/32"}]));
        assert!(check_allowed(&ipv6_scope, &nets(&["0.0.0.0/0"])).is_err());
        assert!(check_allowed(&ipv6_scope, &nets(&["2001:db8::/16"])).is_ok());
        // The first refused target in canonical order is reported with its 1-based index.
        let two = scope(json!([{"cidr": "10.1.0.0/16"}, {"cidr": "10.2.0.0/16"}]));
        let e = check_allowed(&two, &nets(&["192.168.0.0/16"])).unwrap_err();
        assert_eq!(
            (e.index, e.target),
            (1, "10.1.0.0/16".parse::<IpNet>().unwrap())
        );
        let partial = check_allowed(&two, &nets(&["10.1.0.0/16"])).unwrap_err();
        assert_eq!(partial.index, 2);
    }

    #[test]
    fn build_refuses_a_target_outside_the_allow_list() {
        let s = scope(json!([{"cidr": "10.20.30.0/24"}]));
        let e = build(ROOT, &s, &[], &nets(&["10.99.0.0/16"]), false).unwrap_err();
        assert!(matches!(e, TargetRefused::NotAllowed(ref n) if n.index == 1));
        assert!(e.to_string().contains("10.20.30.0/24"));
        assert!(build(ROOT, &s, &[], &[], false).is_err());
        assert!(build(ROOT, &s, &[], &nets(&["10.20.0.0/16"]), false).is_ok());
    }

    #[test]
    fn an_allowed_scope_builds_the_same_hash_and_objects_whatever_the_allow_list() {
        let s = scope(json!([{"cidr": "10.20.30.0/24", "ports": [443]}]));
        let deny = nets(&["10.20.30.0/26"]);
        let a = build(ROOT, &s, &deny, &nets(&["10.20.0.0/16"]), true).unwrap();
        let b = build(
            ROOT,
            &s,
            &deny,
            &nets(&["10.0.0.0/8", "10.20.30.0/24"]),
            true,
        )
        .unwrap();
        assert_eq!(a, b);
        assert_eq!(a.hash, scope_hash(&s, &deny));
    }

    #[test]
    fn deny_is_reported_before_allow() {
        let s = scope(json!([{"cidr": "10.20.30.0/24"}]));
        let e = build(ROOT, &s, &nets(&["10.20.0.0/16"]), &[], false).unwrap_err();
        assert!(matches!(e, TargetRefused::Denied(_)));
        // A scope with one denied and one unlisted target also reports the deny.
        let two = scope(json!([{"cidr": "10.1.0.0/16"}, {"cidr": "10.2.0.0/16"}]));
        let e = build(
            ROOT,
            &two,
            &nets(&["10.2.0.0/16"]),
            &nets(&["10.1.0.0/16"]),
            false,
        )
        .unwrap_err();
        assert!(matches!(e, TargetRefused::Denied(ref d) if d.index == 2));
    }

    #[test]
    fn check_ranges_is_the_two_checks_in_order() {
        let s = scope(json!([{"cidr": "10.20.30.0/24"}]));
        assert!(check_ranges(&s, &[], &nets(&["10.20.0.0/16"])).is_ok());
        assert!(matches!(
            check_ranges(&s, &[], &[]),
            Err(TargetRefused::NotAllowed(_))
        ));
        assert!(matches!(
            check_ranges(&s, &nets(&["10.20.30.0/24"]), &[]),
            Err(TargetRefused::Denied(_))
        ));
    }

    #[test]
    fn an_allow_entry_inside_a_deny_range_admits_nothing() {
        let s = scope(json!([{"cidr": "10.20.30.0/24"}]));
        let e = build(
            ROOT,
            &s,
            &nets(&["10.20.0.0/16"]),
            &nets(&["10.20.30.0/24"]),
            false,
        )
        .unwrap_err();
        assert!(matches!(e, TargetRefused::Denied(_)));
    }
}
