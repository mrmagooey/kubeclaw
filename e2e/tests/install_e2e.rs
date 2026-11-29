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
// pattern `turn.rs`/`capability.rs` use: this suite's setup restarts shared broker/coordinator
// Deployments and assumes serial execution against one shared cluster,
// per the documented assumption at `e2e/cluster-up.sh:392`.
mod support;

use std::sync::OnceLock;
use std::time::Duration;

use kubeclaw_broker::KeyRing;

use support::{kubectl, kubectl_cmd, kubectl_run_rm, kustomize, mint, PortForward, NAMESPACE};

/// Same convention as every other e2e test file in this crate (turn.rs,
/// capability.rs): the signing-key seed + broker/coordinator restart is
/// expensive (two rollouts, ~3 minutes combined), so it runs once per test
/// binary, cached, rather than once per test.
fn broker_and_coordinator() -> &'static KeyRing {
    static KEYRING: OnceLock<KeyRing> = OnceLock::new();
    KEYRING.get_or_init(|| {
        support::adopt_or_bring_up().map(|(ring, _)| ring)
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

    // Before/after count, not a bare post-request content match --
    // mirrors tunnel.rs's own `wait_for_a_new_denial_audit_line`
    // technique (generalized into `support::wait_for_a_new_matching_log_line`,
    // quality-review round 2 finding #3): a single immediate `--tail=200`
    // read races log-visibility latency, AND on a persistent,
    // not-restarted-between-runs cluster a STALE `decision=denied` line
    // left over from a previous run of this same test could otherwise
    // satisfy the match for free, even if this run's own audit write
    // regressed.
    let is_rebind_denial =
        |l: &str| l.contains("entry=rebind-probe") && l.contains("decision=denied");
    let before = support::count_matching_log_lines("broker", is_rebind_denial)
        .expect("read the broker's logs for the denial audit-line baseline count");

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

    support::wait_for_a_new_matching_log_line(
        "broker",
        before,
        is_rebind_denial,
        Duration::from_secs(15),
    )
    .expect(
        "expected a NEW decision=denied audit line for rebind-probe (not a stale one from a \
         prior run)",
    );
}

/// One `nslookup <name> <server>` query's outcome, decided unambiguously
/// (quality-review round 2, findings #1/#2):
/// - `resolved = true` requires BOTH a zero `nslookup` exit AND an answer
///   `Name:` line naming the queried host exactly.
/// - `resolved = false` is only ever returned when BOTH a nonzero exit AND
///   no such `Name:` line held -- never merely inferred from one signal
///   alone, and never from `kubectl_run_rm` erroring (see
///   `run_paired_dns_probe`'s doc comment: that's a hard `panic!`, not a
///   negative result).
///
/// Any other combination (e.g. a zero exit with no answer, or vice versa)
/// is an ambiguous outcome this harness doesn't understand well enough to
/// call either way, and also panics rather than silently picking a side.
struct DnsProbeResult {
    resolved: bool,
    raw: String,
}

/// Runs two `nslookup <name> <server>` queries -- a negative and its
/// positive control -- inside ONE pid-suffixed, pre-deleted, self-cleaning
/// busybox pod, so a probe that can't do DNS at all (`ImagePullBackOff`,
/// scheduling failure, node capacity, `kubectl run`'s own
/// `--pod-running-timeout=1m0s`, ...) fails BOTH halves together instead
/// of only whichever pod happened not to schedule (quality-review round 2
/// finding #1: two independently-scheduled probe pods meant a lone
/// scheduling failure on one could leave the other's assertion looking
/// like a clean pass). `nslookup HOST SERVER` queries `SERVER` directly,
/// bypassing the pod's own `/etc/resolv.conf` entirely, so no
/// `dnsPolicy`/`dnsConfig` override is needed on the pod itself -- one
/// less hand-built Pod-spec JSON string to get wrong (round 1 already
/// found one real mistake in this same file's `--overrides` JSON: a
/// `labels` field nested under `spec` instead of `metadata`).
///
/// Self-reporting via `PROBE-RAN`/`NSLOOKUP-EXIT-*` markers printed by the
/// shell script itself: `kubectl_run_rm` erroring, or `PROBE-RAN` being
/// absent from its stdout, means the probe never definitively ran to
/// completion, which is a hard `panic!` (harness-broken), never folded
/// into "the negative held" the way a bare `.is_err()` check previously
/// did.
fn run_paired_dns_probe(
    pod_name: &str,
    query_a: (&str, &str),
    query_b: (&str, &str),
) -> (DnsProbeResult, DnsProbeResult) {
    let _ = kubectl(&[
        "-n",
        NAMESPACE,
        "delete",
        "pod",
        pod_name,
        "--ignore-not-found",
        "--wait=true",
    ]);
    let (name_a, server_a) = query_a;
    let (name_b, server_b) = query_b;
    let script = format!(
        "echo PROBE-RAN; nslookup {name_a} {server_a}; echo NSLOOKUP-EXIT-A=$?; \
         nslookup {name_b} {server_b}; echo NSLOOKUP-EXIT-B=$?"
    );
    let raw = kubectl_run_rm(&[
        "-n",
        NAMESPACE,
        "run",
        pod_name,
        "--rm",
        "-i",
        "--restart=Never",
        "--image=busybox:1.36",
        "--",
        "sh",
        "-c",
        &script,
    ])
    .unwrap_or_else(|e| {
        panic!(
            "HARNESS_BROKEN: kubectl run for DNS probe {pod_name:?} itself failed - can't tell \
             whether either query resolved: {e}"
        )
    });
    assert!(
        raw.contains("PROBE-RAN"),
        "HARNESS_BROKEN: DNS probe {pod_name:?} produced no PROBE-RAN marker - it likely never \
         actually ran: {raw}"
    );
    (
        parse_dns_probe_result(&raw, name_a, "NSLOOKUP-EXIT-A="),
        parse_dns_probe_result(&raw, name_b, "NSLOOKUP-EXIT-B="),
    )
}

fn parse_dns_probe_result(raw: &str, name: &str, exit_marker: &str) -> DnsProbeResult {
    let exit_line = raw
        .lines()
        .find(|l| l.starts_with(exit_marker))
        .unwrap_or_else(|| {
            panic!("HARNESS_BROKEN: no {exit_marker} line in DNS probe output: {raw}")
        });
    let exit_code: i32 = exit_line
        .trim_start_matches(exit_marker)
        .trim()
        .parse()
        .unwrap_or_else(|_| {
            panic!("HARNESS_BROKEN: unparseable {exit_marker} line {exit_line:?}: {raw}")
        });
    // Only this query's own output counts: the lines after the previous
    // query's `NSLOOKUP-EXIT-*` marker (or the start) up to this query's
    // marker. Both halves of a paired probe may query the SAME name, so
    // scanning the whole output would credit one query with the other's
    // answer (found by the final e2e gate: a correctly-refused broker-dns
    // query read as "answered" because the restricted-dns control resolved
    // the same FQDN).
    let lines: Vec<&str> = raw.lines().collect();
    let end = lines
        .iter()
        .position(|l| l.starts_with(exit_marker))
        .expect("exit line found above");
    let start = lines[..end]
        .iter()
        .rposition(|l| l.starts_with("NSLOOKUP-EXIT-"))
        .map_or(0, |i| i + 1);
    // An answer `Name:` line naming the queried host EXACTLY -- not any
    // `Address:` line, which busybox prints for the SERVER on every
    // outcome, resolved or not (quality-review finding #2: the previous
    // `.contains("Address")` check couldn't actually discriminate the two
    // cases at all).
    let has_answer = lines[start..end].iter().any(|l| {
        l.trim()
            .strip_prefix("Name:")
            .map(|rest| rest.trim() == name)
            .unwrap_or(false)
    });
    let resolved = exit_code == 0 && has_answer;
    let unresolved = exit_code != 0 && !has_answer;
    assert!(
        resolved || unresolved,
        "HARNESS_BROKEN: ambiguous nslookup outcome for {name:?} (exit={exit_code}, \
         has_answer={has_answer}) - neither a clean resolve nor a clean refusal: {raw}"
    );
    DnsProbeResult {
        resolved,
        raw: raw.to_string(),
    }
}

#[test]
fn a_t3_pod_cannot_resolve_upstream_example_test_but_can_resolve_the_broker() {
    // Negative, with a positive control from the SAME probe pod, in the
    // same assertion set (spec §4's project-wide convention, tightened by
    // quality-review round 2 finding #1/#2 to share fate with the
    // negative rather than run as a separate pod): restricted-dns
    // (deploy/base/restricted-dns.yaml) has no `forward` clause at all, so
    // querying it directly for an external name must fail while the same
    // pod, same invocation, querying it for an in-cluster name (via its
    // `kubernetes` plugin) must succeed.
    let pod = format!("install-dns-probe-t3-{}", std::process::id());
    let (external, internal) = run_paired_dns_probe(
        &pod,
        ("upstream.example.test", "10.96.0.53"),
        ("broker.kubeclaw-e2e.svc.cluster.local", "10.96.0.53"),
    );
    assert!(
        !external.resolved,
        "restricted-dns must not resolve an external name - it has no `forward` configured: {}",
        external.raw
    );
    assert!(
        internal.resolved,
        "restricted-dns must still resolve broker.kubeclaw-e2e.svc.cluster.local from the SAME \
         probe pod that just failed to resolve the external name: {}",
        internal.raw
    );
}

#[test]
fn a_non_broker_pod_cannot_query_broker_dns_but_the_broker_can() {
    // Negative (NetworkPolicy-enforced: broker-dns-ingress,
    // deploy/base/broker-dns.yaml, allows only `podSelector: {app:
    // broker}`), with a positive control from the SAME probe pod (the
    // identical query, against restricted-dns instead of broker-dns --
    // quality-review round 2 finding #1: without this, a probe pod that
    // can't do DNS at all for unrelated reasons, e.g. a scheduling
    // failure, would make the negative pass vacuously). This probe pod
    // carries none of the broker's labels, so broker-dns-ingress's
    // podSelector alone is what must block the first query - no extra
    // labelling is needed to make that true, and none is added here.
    let pod = format!("install-broker-dns-probe-{}", std::process::id());
    let (denied, control) = run_paired_dns_probe(
        &pod,
        ("broker.kubeclaw-e2e.svc.cluster.local", "10.96.0.54"),
        ("broker.kubeclaw-e2e.svc.cluster.local", "10.96.0.53"),
    );
    assert!(
        !denied.resolved,
        "a non-broker pod must not be able to query broker-dns: {}",
        denied.raw
    );
    assert!(
        control.resolved,
        "HARNESS_BROKEN: the SAME probe pod's positive control (the identical name resolved via \
         restricted-dns instead) also failed - can't tell whether the negative above proves \
         anything about broker-dns specifically, or just that this pod can't do DNS at all: {}",
        control.raw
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
/// it now fails (the `denied` query's `DnsProbeResult.resolved` flips to
/// `true` -- its `nslookup` now exits 0 with an answer `Name:` line),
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
/// waiting for the rollout the same way `support::wait_for_rollout_stable`
/// (e2e/tests/support/mod.rs, used by the bring-up and adopt paths) does before trusting the cluster again.
#[test]
#[ignore = "requires rebuilding and redeploying the broker image with I10 reverted -- run manually per this test's own doc comment"]
fn mutation_check_i10_resolver_filter_is_load_bearing() {}

/// RAII guard for `production_overlay_passes_a_server_side_dry_run`'s
/// `kubeclaw` namespace: deletes it on drop -- including on assertion
/// panic, since `Drop` still runs during unwind -- but only if this test
/// run is the one that created it. If `kubeclaw` already existed before
/// this test ran (another test run, or an operator's own install on this
/// shared cluster), this must not delete a namespace it doesn't own.
struct NamespaceGuard {
    created_by_this_run: bool,
}

impl Drop for NamespaceGuard {
    fn drop(&mut self) {
        if self.created_by_this_run {
            let _ = kubectl_cmd()
                .args([
                    "delete",
                    "namespace",
                    "kubeclaw",
                    "--ignore-not-found",
                    "--wait=false",
                ])
                .output();
        }
    }
}

// Integration level (spec §4): confirms the API server actually accepts
// the production overlay's objects, not just that kustomize can render
// them. Runs against the live e2e cluster's `kubeclaw` namespace (not `kubeclaw-e2e`, which every other test in this file uses; moved here from the cluster-free install_render.rs because it needs an API server),
// created idempotently for this purpose (dry-run=server still requires
// the target namespace to exist -- NamespaceLifecycle admission rejects
// otherwise). --dry-run=server never persists anything past this call,
// and `NamespaceGuard` above cleans up the namespace itself afterwards
// (fix round 1: leaving it behind forever was the earlier defect --
// this cluster's own hygiene practice already treats accumulating
// leftover namespaces as a real problem, not a harmless one).
//
// The namespace name is kept as the fixed literal `kubeclaw` rather than
// a per-run unique scratch namespace: kustomize bakes `namespace:
// kubeclaw` into every rendered object at render time (this overlay's
// own `kustomization.yaml`), so a differently-named namespace would
// require rewriting that baked-in string before piping into `kubectl
// apply` -- real extra work for marginal benefit, since this test is not
// run concurrently by multiple callers and needs no per-run isolation.
//
// Note on pinned Service ClusterIPs (10.96.0.53/.54, deploy/base/
// restricted-dns.yaml and broker-dns.yaml): confirmed from Kubernetes
// source, not assumed, that a server-side dry-run does NOT reject an
// already-allocated ClusterIP. Both allocator generations skip the
// "is this IP already taken" check specifically under dry-run:
// - legacy bitmap allocator (pkg/registry/core/service/ipallocator/
//   bitmap.go, `func (r *Range) allocate`): "if dryRun { // Don't
//   bother to check whether the IP is actually free. It's racy and
//   not worth the effort to plumb any further. return nil }" -- this
//   runs *before* the real `r.alloc.Allocate(offset)` call that would
//   return `ErrAllocated`.
// - current IPAddress-object-based allocator (pkg/registry/core/
//   service/ipallocator/ipallocator.go, `func (a *Allocator)
//   allocateService`): same shape -- `if dryRun { return nil }` runs
//   before `a.createIPAddress(...)`, after only an in-range check.
// Both only validate the requested IP falls within the CIDR
// (`ErrNotInRange`); neither ever calls into the code path that would
// detect a collision with an already-allocated IP. So this test's
// pinned ClusterIPs colliding with the live e2e install's own
// restricted-dns/broker-dns Services is not a real risk here, and the
// rendered YAML is piped into the dry-run unmodified (no ClusterIP
// stripping needed).
#[test]
fn production_overlay_passes_a_server_side_dry_run() {
    // Ownership is decided by a single atomic `kubectl create namespace`
    // call, not by a prior `get` -- a get-then-create pair is a TOCTOU
    // race (another process could create the namespace between the get
    // and this run's own apply, and this run would then wrongly believe
    // it owns -- and later delete -- a namespace it never created).
    // Namespace creation at the API server is atomic: at most one racing
    // `create` for the same name can ever succeed, so this command's own
    // exit status is the single source of truth for ownership.
    let create = kubectl_cmd()
        .args(["create", "namespace", "kubeclaw"])
        .output()
        .expect("failed to spawn kubectl create namespace");
    let created_by_this_run = if create.status.success() {
        true
    } else if String::from_utf8_lossy(&create.stderr).contains("AlreadyExists") {
        // Pre-existing (another test run, or an operator's own install
        // on this shared cluster) -- not ours to delete.
        false
    } else {
        panic!(
            "kubectl create namespace kubeclaw failed unexpectedly:\n{}",
            String::from_utf8_lossy(&create.stderr)
        );
    };
    let _guard = NamespaceGuard {
        created_by_this_run,
    };

    let rendered = kustomize("deploy/overlays/production");
    // The production overlay's images are unresolvable placeholders
    // (REGISTRY/CHANGEME, Step 3) -- fine for a schema/admission
    // dry-run, which never pulls an image, only validates the object.
    let mut apply = kubectl_cmd()
        .args(["apply", "--dry-run=server", "-f", "-"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("failed to spawn kubectl apply --dry-run=server");
    {
        use std::io::Write;
        apply
            .stdin
            .take()
            .unwrap()
            .write_all(rendered.as_bytes())
            .unwrap();
    }
    let out = apply.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "server-side dry-run of the production overlay failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}
