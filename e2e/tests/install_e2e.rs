// e2e/tests/install_e2e.rs
//
// I8/I10 e2e proof (docs/specs/2026-09-27-v2-install.md §4): the broker
// resolves an external hostname only via broker-dns -> fake-public-dns
// (never restricted-dns, which has no forward), and I10's resolver filter
// distinguishes a public answer (external-echo, allowed) from an internal
// one (rebind-probe, denied) for the SAME kind of request through the
// SAME code path. Also proves the DNS containment T1/T3 depend on
// (restricted-dns forwards nothing external, but still resolves an
// in-cluster Service) and broker-dns's own ingress restriction (only the
// broker itself may query it).
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` with the install-path
// manifests applied (fake-public-dns, echo-upstream, restricted-dns,
// broker-dns, and the external-echo/rebind-probe catalog entries in
// e2e/manifests/broker-catalog-patch.yaml), and must run with
// `--test-threads=1` -- the same per-file `OnceLock`-cached bring-up
// pattern `turn.rs`/`capability.rs` use (not `egress.rs`'s stronger
// cross-process `acquire_bringup_lock`, which this file does not need or
// replicate): this suite's setup restarts shared broker/coordinator
// Deployments and assumes serial execution against one shared cluster,
// per the documented assumption at `e2e/cluster-up.sh:392`.
mod support;

use std::sync::OnceLock;

use kubeclaw_broker::KeyRing;

use support::{kubectl, kubectl_run_rm, mint, PortForward, NAMESPACE};

/// Same convention as every other e2e test file in this crate (turn.rs,
/// capability.rs): the signing-key seed + broker/coordinator restart is
/// expensive (two rollouts, ~3 minutes combined), so it runs once per test
/// binary, cached, rather than once per test.
fn broker_and_coordinator() -> &'static KeyRing {
    static KEYRING: OnceLock<KeyRing> = OnceLock::new();
    KEYRING.get_or_init(|| {
        support::bring_up_broker_and_coordinator()
            .expect("failed to seed the shared signing key and bring up broker + coordinator")
    })
}

/// A live port-forward to svc/broker:8443 plus a token good for both
/// `external-echo` and `rebind-probe` -- every test below needs the
/// identical pair. Not itself cached: a `PortForward` owns one local
/// ephemeral port and is killed on `Drop`, so each test gets its own.
struct InstallBroker {
    base_url: String,
    token: String,
    _pf: PortForward,
}

fn bring_up_broker_and_coordinator_for_install_tests() -> InstallBroker {
    let keyring = broker_and_coordinator();
    let token = mint(
        keyring,
        "install-e2e",
        "install-e2e-principal",
        &["external-echo", "rebind-probe"],
        300,
    )
    .expect("mint a token good for external-echo and rebind-probe");
    let pf = PortForward::start("broker", 8443).expect("port-forward to svc/broker:8443");
    // The broker's own 8443 listener is plain HTTP, not TLS, despite the
    // port choice -- confirmed by broker-catalog-patch.yaml's own
    // `base_url_envs` entries, which all name it back to itself as
    // `http://broker.kubeclaw-e2e.svc.cluster.local:8443/...`.
    let base_url = format!("http://127.0.0.1:{}", pf.local_port);
    InstallBroker {
        base_url,
        token,
        _pf: pf,
    }
}

#[test]
fn external_echo_round_trips_through_broker_dns_and_fake_public_dns() {
    let install = bring_up_broker_and_coordinator_for_install_tests();
    let resp = reqwest::blocking::Client::new()
        .get(format!("{}/external-echo/get", install.base_url))
        .header("x-kubeclaw-token", &install.token)
        .send()
        .expect("request through external-echo");
    assert_eq!(
        resp.status(),
        reqwest::StatusCode::OK,
        "external-echo must succeed: the broker resolves upstream.example.test via \
         broker-dns -> fake-public-dns and dials the real (off-cluster) target"
    );
}

#[test]
fn rebind_probe_is_denied_with_external_echo_as_the_positive_control() {
    let install = bring_up_broker_and_coordinator_for_install_tests();

    // Positive control, in the SAME test: the sibling entry succeeds --
    // same request shape, same token, same resolution chain (broker-dns
    // -> fake-public-dns), only the resolved address differs (public vs
    // internal). Without this, "rebind-probe is denied" can't be told
    // apart from "everything through this token/route shape is denied".
    let ok = reqwest::blocking::Client::new()
        .get(format!("{}/external-echo/get", install.base_url))
        .header("x-kubeclaw-token", &install.token)
        .send()
        .expect("request through external-echo");
    assert_eq!(ok.status(), reqwest::StatusCode::OK);

    // rebind.example.test resolves (via fake-public-dns, through
    // broker-dns) to echo-upstream's pinned ClusterIP (10.96.0.60,
    // e2e/manifests/echo-upstream.yaml) -- an internal address I10's
    // resolver filter must deny.
    let denied = reqwest::blocking::Client::new()
        .get(format!("{}/rebind-probe/get", install.base_url))
        .header("x-kubeclaw-token", &install.token)
        .send()
        .expect("request through rebind-probe");
    assert_eq!(denied.status(), reqwest::StatusCode::FORBIDDEN);

    let logs = kubectl(&["-n", NAMESPACE, "logs", "deployment/broker", "--tail=200"])
        .expect("read the broker's logs for the denial audit line");
    assert!(
        logs.contains("entry=rebind-probe") && logs.contains("decision=denied"),
        "expected a decision=denied audit line for rebind-probe: {logs}"
    );
}

#[test]
fn a_t3_pod_cannot_resolve_upstream_example_test_but_can_resolve_the_broker() {
    // Negative, with a positive control in the same assertion set (spec
    // §4's project-wide convention): restricted-dns
    // (deploy/base/restricted-dns.yaml) has no `forward` clause at all, so
    // a workload pod pinned to it (dnsPolicy: None, nameservers: the
    // pinned restricted-dns ClusterIP 10.96.0.53) must fail to resolve an
    // external name while still resolving an in-cluster one via
    // restricted-dns's own `kubernetes` plugin. Fully-qualified names only
    // (no `dnsConfig.searches` is set): a bare "broker" would depend on a
    // search-domain suffix `dnsPolicy: None` never supplies for free.
    let pid = std::process::id();
    let external_pod = format!("install-dns-probe-external-{pid}");
    let external = kubectl_run_rm(&[
        "-n",
        NAMESPACE,
        "run",
        &external_pod,
        "--rm",
        "-i",
        "--restart=Never",
        "--image=busybox:1.36",
        "--overrides",
        r#"{"spec":{"dnsPolicy":"None","dnsConfig":{"nameservers":["10.96.0.53"]}}}"#,
        "--",
        "nslookup",
        "upstream.example.test",
    ]);
    assert!(
        external.is_err() || !external.unwrap().contains("Address"),
        "restricted-dns must not resolve an external name - it has no `forward` configured"
    );

    let internal_pod = format!("install-dns-probe-internal-{pid}");
    let internal = kubectl_run_rm(&[
        "-n",
        NAMESPACE,
        "run",
        &internal_pod,
        "--rm",
        "-i",
        "--restart=Never",
        "--image=busybox:1.36",
        "--overrides",
        r#"{"spec":{"dnsPolicy":"None","dnsConfig":{"nameservers":["10.96.0.53"]}}}"#,
        "--",
        "nslookup",
        "broker.kubeclaw-e2e.svc.cluster.local",
    ])
    .expect(
        "resolving the in-cluster broker Service must succeed via restricted-dns's own \
         `kubernetes` plugin",
    );
    assert!(
        internal.contains("Address"),
        "restricted-dns must still resolve broker.kubeclaw-e2e.svc.cluster.local: {internal}"
    );
}

#[test]
fn a_non_broker_pod_cannot_query_broker_dns_but_the_broker_can() {
    // Negative (NetworkPolicy-enforced: broker-dns-ingress,
    // deploy/base/broker-dns.yaml, allows only `podSelector: {app:
    // broker}`), with the broker itself as the in-cluster positive
    // control -- proven indirectly by
    // external_echo_round_trips_through_broker_dns_and_fake_public_dns
    // above, which already depends on the broker reaching broker-dns
    // (10.96.0.54) to pass. This probe pod carries none of the broker's
    // labels, so broker-dns-ingress's podSelector alone is what must block
    // it - no extra labelling is needed to make that true, and none is
    // added here.
    let pod = format!("install-broker-dns-probe-{}", std::process::id());
    let denied = kubectl_run_rm(&[
        "-n",
        NAMESPACE,
        "run",
        &pod,
        "--rm",
        "-i",
        "--restart=Never",
        "--image=busybox:1.36",
        "--overrides",
        r#"{"spec":{"dnsPolicy":"None","dnsConfig":{"nameservers":["10.96.0.54"]}}}"#,
        "--",
        "nslookup",
        "broker.kubeclaw-e2e.svc.cluster.local",
    ]);
    assert!(
        denied.is_err() || !denied.unwrap().contains("Address"),
        "a non-broker pod must not be able to query broker-dns"
    );
}

/// Mutation check 1/3 (spec §4): remove broker-dns-ingress and confirm
/// `a_non_broker_pod_cannot_query_broker_dns_but_the_broker_can`'s own
/// NEGATIVE assertion (currently expecting the unlabelled probe pod's
/// `nslookup` to be denied) now FAILS instead -- because
/// `broker-dns-ingress` is the *only* NetworkPolicy selecting `broker-dns`
/// for Ingress (deploy/base/broker-dns.yaml), deleting it makes
/// `broker-dns` default-allow, so the same probe that was previously
/// denied now resolves `broker.kubeclaw-e2e.svc.cluster.local`
/// successfully and the test's `assert!` flips to failing. (NOT
/// `external_echo_round_trips_through_broker_dns_and_fake_public_dns`:
/// that test only exercises the broker's own path, which
/// `broker-dns-ingress`'s `from: podSelector: {app: broker}` clause
/// already allows unconditionally -- removing the policy can only widen
/// who *else* may reach `broker-dns`, it cannot break a path that was
/// never gated by this policy in the first place, so that test cannot
/// flip from this mutation.) Run manually:
///   kubectl -n kubeclaw-e2e delete networkpolicy broker-dns-ingress
///   cd e2e && cargo test --test install_e2e a_non_broker_pod_cannot_query_broker_dns_but_the_broker_can -- --exact
/// (selects exactly that one, non-ignored test -- confirmed via
/// `cargo test --test install_e2e <name> -- --exact --list`) and confirm
/// it now fails (the probe's `nslookup` output now contains "Address"),
/// then:
///   kubectl apply -k e2e/manifests
/// to restore it.
#[test]
#[ignore = "mutates shared cluster NetworkPolicy state -- run manually per this test's own doc comment"]
fn mutation_check_broker_dns_ingress_policy_is_load_bearing() {}

/// Mutation check 2/3: repoint the broker's own dnsConfig back at
/// restricted-dns instead of broker-dns:
///   kubectl -n kubeclaw-e2e patch deployment broker --type=json -p \
///     '[{"op":"replace","path":"/spec/template/spec/dnsConfig/nameservers/0","value":"10.96.0.53"}]'
///   cd e2e && cargo test --test install_e2e external_echo_round_trips_through_broker_dns_and_fake_public_dns -- --exact
/// (selects exactly that one, non-ignored test -- confirmed via
/// `cargo test --test install_e2e <name> -- --exact --list`) and confirm
/// it now fails (restricted-dns has no `forward`, so upstream.example.test
/// no longer resolves at all). Restore with:
///   kubectl -n kubeclaw-e2e patch deployment broker --type=json -p \
///     '[{"op":"replace","path":"/spec/template/spec/dnsConfig/nameservers/0","value":"10.96.0.54"}]'
#[test]
#[ignore = "mutates shared cluster Deployment state -- run manually per this test's own doc comment"]
fn mutation_check_broker_dns_repoint_is_load_bearing() {}

/// Mutation check 3/3: revert Task 1's I10 filter (temporarily restore the
/// pre-Task-1 `Err(e) => opaque_error(BAD_GATEWAY, ...)` branch in
/// `crates/broker/src/proxy.rs`, with no `is_resolver_denied` check at
/// all), rebuild the broker image, redeploy, and confirm:
///   cd e2e && cargo test --test install_e2e rebind_probe_is_denied_with_external_echo_as_the_positive_control -- --exact
/// (selects exactly that one, non-ignored test -- confirmed via
/// `cargo test --test install_e2e <name> -- --exact --list`) now fails
/// (rebind-probe would reach echo-upstream's internal ClusterIP and
/// succeed with a 200, or at best a generic 502, instead of the expected
/// 403 with a `decision=denied` audit line). Restore with:
///   git checkout -- crates/broker/src/proxy.rs
/// (or otherwise re-apply the `is_resolver_denied` branch this reverted),
/// then rebuild the broker's `:e2e` image the same way `cluster-up.sh`
/// originally built it and redeploy:
///   kubectl -n kubeclaw-e2e rollout restart deployment/broker
/// waiting for the rollout the same way `bring_up_broker_and_coordinator`
/// (e2e/tests/support/mod.rs) does before trusting the cluster again.
#[test]
#[ignore = "requires rebuilding and redeploying the broker image with I10 reverted -- run manually per this test's own doc comment"]
fn mutation_check_i10_resolver_filter_is_load_bearing() {}
