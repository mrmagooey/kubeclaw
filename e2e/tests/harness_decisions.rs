//! Pure decision functions of the e2e support code, tested without a cluster (docs/specs/2026-10-27-v2-test-speed.md section 8).
use support::{
    adopt_needs_settle, rollout_settled, rollout_timeout_for, credential_from_logs, parse_dex_lifetime, current_exe_stem, exe_stem_of, forward_needs_recreate, host_seed_argv, is_backend_owner, keyring_adoption, should_heal, BringUpReason, KeyringDecision, RolloutStatus,
    BACKEND_OWNER_BINARIES,
};

mod support;

fn done() -> RolloutStatus {
    RolloutStatus { generation: 7, observed_generation: 7, replicas: 1, updated: 1, ready: 1 }
}

const M: &str = "gen-1";

#[test]
fn adoption_requires_every_condition_one_at_a_time() {
    let ok = |parses, secret, t: [Option<&str>; 2], r| keyring_adoption(parses, secret, t, r);
    assert_eq!(ok(true, Some(M), [Some(M), Some(M)], [done(), done()]), KeyringDecision::Adopt);
    assert_eq!(
        ok(false, Some(M), [Some(M), Some(M)], [done(), done()]),
        KeyringDecision::BringUp(BringUpReason::SecretUnparsable)
    );
    assert_eq!(
        ok(true, None, [Some(M), Some(M)], [done(), done()]),
        KeyringDecision::BringUp(BringUpReason::NoMarker)
    );
    // a template without the marker, either one
    assert_eq!(
        ok(true, Some(M), [None, Some(M)], [done(), done()]),
        KeyringDecision::BringUp(BringUpReason::MarkerMismatch)
    );
    assert_eq!(
        ok(true, Some(M), [Some(M), None], [done(), done()]),
        KeyringDecision::BringUp(BringUpReason::MarkerMismatch)
    );
    // a template with another generation, either one
    assert_eq!(
        ok(true, Some(M), [Some("gen-0"), Some(M)], [done(), done()]),
        KeyringDecision::BringUp(BringUpReason::MarkerMismatch)
    );
    assert_eq!(
        ok(true, Some(M), [Some(M), Some("gen-0")], [done(), done()]),
        KeyringDecision::BringUp(BringUpReason::MarkerMismatch)
    );
}

#[test]
fn a_rollout_that_is_not_complete_never_adopts() {
    let t = [Some(M), Some(M)];
    let incomplete = [
        RolloutStatus { observed_generation: 6, ..done() },       // the controller has not seen the latest template
        RolloutStatus { updated: 0, ..done() },                   // new pods not created yet
        RolloutStatus { ready: 0, ..done() },                     // new pod not ready
        RolloutStatus { replicas: 2, updated: 1, ready: 1, ..done() }, // old pod still counted
        RolloutStatus { replicas: 2, updated: 2, ready: 1, ..done() }, // one ready of two
        RolloutStatus { replicas: 2, updated: 1, ready: 2, ..done() }, // updated alone short, ready full
        RolloutStatus { replicas: 0, updated: 0, ready: 0, ..done() }, // scaled to zero: nothing runs the key
    ];
    for (i, bad) in incomplete.into_iter().enumerate() {
        assert!(!bad.complete(), "case {i}");
        for slot in 0..2 {
            let mut r = [done(), done()];
            r[slot] = bad;
            assert_eq!(
                keyring_adoption(true, Some(M), t, r),
                KeyringDecision::BringUp(BringUpReason::RolloutIncomplete),
                "case {i} slot {slot}"
            );
        }
    }
}

#[test]
fn templates_equal_to_each_other_but_not_to_the_secret_bring_up() {
    assert_eq!(
        keyring_adoption(true, Some(M), [Some("gen-0"), Some("gen-0")], [done(), done()]),
        KeyringDecision::BringUp(BringUpReason::MarkerMismatch)
    );
}

#[test]
fn lingering_pods_mean_settle_before_adopting() {
    assert!(!adopt_needs_settle(1, 0, 1), "one pod, none terminating: adopt now");
    assert!(adopt_needs_settle(1, 1, 1), "complete but a pod is terminating");
    assert!(adopt_needs_settle(2, 0, 1), "more pods than replicas");
    assert!(adopt_needs_settle(2, 1, 1));
}

#[test]
fn a_single_replica_rollout_settles_on_exactly_one_pod_as_before() {
    assert!(rollout_settled(1, 0, 1));
    assert!(!rollout_settled(2, 1, 1), "the old pod still terminating");
    assert!(rollout_settled(1, 1, 1), "unchanged from the one-pod wait: one pod of any state settles");
    assert!(!rollout_settled(0, 0, 1));
    assert_eq!(rollout_timeout_for(std::time::Duration::from_secs(120), 1), std::time::Duration::from_secs(120));
}

#[test]
fn several_replicas_settle_on_spec_replicas_pods_not_terminating() {
    // The HA profile's three active coordinators (HA R11): a replaced pod drains while it terminates and is not waited for.
    assert!(rollout_settled(3, 0, 3));
    assert!(rollout_settled(4, 1, 3), "three new pods, one old pod still draining");
    assert!(rollout_settled(6, 3, 3));
    assert!(!rollout_settled(1, 0, 3), "the bring-up's one-pod rule never holds for three replicas");
    assert!(!rollout_settled(4, 0, 3), "a surge pod not yet terminated");
    assert!(!rollout_settled(3, 1, 3));
    assert_eq!(rollout_timeout_for(std::time::Duration::from_secs(120), 3), std::time::Duration::from_secs(360));
}

#[test]
fn owner_binaries_match_on_the_exe_stem_and_never_heal() {
    assert_eq!(BACKEND_OWNER_BINARIES, ["secret_backends", "capability_user_credentials"]);
    // cargo names test binaries <stem>-<16 hex digits>
    assert_eq!(exe_stem_of("secret_backends-0123456789abcdef"), "secret_backends");
    assert_eq!(exe_stem_of("capability_user_credentials-fedcba9876543210"), "capability_user_credentials");
    assert_eq!(exe_stem_of("turn-0123456789abcdef"), "turn");
    assert_eq!(exe_stem_of("turn"), "turn", "no suffix, nothing to strip");
    assert_eq!(exe_stem_of("capability-user-x"), "capability-user-x", "a dash followed by a non-hash is part of the name");
    for owner in BACKEND_OWNER_BINARIES {
        assert!(is_backend_owner(owner));
        assert!(!should_heal(owner), "{owner} owns the backend state and must not heal it");
        assert!(!should_heal(exe_stem_of(&format!("{owner}-0123456789abcdef"))));
    }
    // a prefix or a longer name is not an owner (capability_user_credentials is an owner, capability_credentials is not)
    for other in ["capability_credentials", "secret_backends_x", "secret", "turn", "identity"] {
        assert!(!is_backend_owner(other), "{other}");
        assert!(should_heal(other), "{other}");
    }
}

/// Pins the wiring, not just the predicate: this very binary is a non-owner, so the housekeeping would heal in it.
#[test]
fn this_binary_resolves_to_its_stem_and_would_heal() {
    assert_eq!(current_exe_stem(), "harness_decisions");
    assert!(should_heal(&current_exe_stem()));
}

#[test]
fn host_seed_argv_swaps_only_the_database_url() {
    let in_cluster = "postgres://kubeclaw:kubeclaw-e2e-password@postgres.kubeclaw-e2e.svc.cluster.local:5432/kubeclaw";
    let args: Vec<String> = [
        "seed-e2e-fixture", "--database-url", in_cluster, "--channel-instance-id", "ci-1", "--channel-type", "http",
        "--principal-username", "u", "--grant-tool", "echo", "--register-tool", "echo:img:cred",
    ]
    .map(String::from)
    .to_vec();
    let host = "postgres://kubeclaw:kubeclaw-e2e-password@127.0.0.1:41234/kubeclaw";
    let out = host_seed_argv(&args, host);
    assert_eq!(out.len(), args.len());
    assert_eq!(out[2], host);
    for (i, (a, b)) in args.iter().zip(&out).enumerate() {
        if i != 2 {
            assert_eq!(a, b, "argument {i} must be untouched");
        }
    }
    assert!(!out.iter().any(|a| a.contains("svc.cluster.local")), "{out:?}");
    // without a --database-url the argv is returned as is
    let bare: Vec<String> = ["seed-e2e-fixture", "--channel-type", "http"].map(String::from).to_vec();
    assert_eq!(host_seed_argv(&bare, host), bare);
}

#[test]
fn the_credential_is_the_channel_credential_line() {
    assert_eq!(credential_from_logs("noise\nCHANNEL_CREDENTIAL= abc123 \nmore").unwrap(), "abc123");
    assert!(credential_from_logs("no credential here").is_err());
    assert!(credential_from_logs("CHANNEL_CREDENTIAL=\n").is_err(), "an empty credential is not a credential");
    assert!(credential_from_logs("CHANNEL_CREDENTIAL=   \n").is_err());
    assert_eq!(credential_from_logs("  \tCHANNEL_CREDENTIAL=tok").unwrap(), "tok", "leading whitespace is tolerated");
}

#[test]
fn a_trailing_database_url_flag_without_a_value_is_left_alone() {
    let args: Vec<String> = ["seed-e2e-fixture", "--database-url"].map(String::from).to_vec();
    assert_eq!(host_seed_argv(&args, "postgres://h"), args);
}

#[test]
fn a_port_forward_is_recreated_only_when_dead() {
    assert!(!forward_needs_recreate(false, true), "a healthy forward must be kept");
    assert!(forward_needs_recreate(true, true));
    assert!(forward_needs_recreate(false, false));
    assert!(forward_needs_recreate(true, false));
}

#[test]
fn the_gate_variable_is_set_on_the_host_child_only() {
    // Source scan of the e2e harness: the variable may be set with `.env(...)` on the host child and as a `--env=` flag of the canary
    // pod, and nowhere in a Deployment manifest or a set-env call.
    let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let host = std::fs::read_to_string(root.join("tests/support/seed_host.rs")).unwrap();
    assert!(host.contains(".env(\"KUBECLAW_ALLOW_SEED_FIXTURE\", \"1\")"));
    let modrs = std::fs::read_to_string(root.join("tests/support/mod.rs")).unwrap();
    assert!(modrs.contains("\"--env=KUBECLAW_ALLOW_SEED_FIXTURE=1\""), "the canary pod path must keep setting the gate in the pod");
    for dir in ["manifests", "../deploy"] {
        let mut stack = vec![root.join(dir)];
        while let Some(p) = stack.pop() {
            let Ok(rd) = std::fs::read_dir(&p) else { continue };
            for e in rd.flatten() {
                let path = e.path();
                if path.is_dir() {
                    stack.push(path);
                } else if let Ok(t) = std::fs::read_to_string(&path) {
                    assert!(!t.contains("KUBECLAW_ALLOW_SEED_FIXTURE"), "{} sets the production seed gate", path.display());
                }
            }
        }
    }
}

#[test]
fn parse_dex_lifetime_reads_the_id_token_expiry_from_the_manifest() {
    use std::time::Duration;
    assert_eq!(parse_dex_lifetime("    expiry:\n      idTokens: \"3m\"\n"), Some(Duration::from_secs(180)));
    assert_eq!(parse_dex_lifetime("idTokens: \"2m\""), Some(Duration::from_secs(120)));
    assert_eq!(parse_dex_lifetime("idTokens: \"90s\""), Some(Duration::from_secs(90)));
    assert_eq!(parse_dex_lifetime("signingKeys: \"6h\""), None);
    assert_eq!(parse_dex_lifetime("idTokens: \"soon\""), None);
    // the committed manifest parses
    let dex = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/manifests/dex.yaml")).unwrap();
    assert!(parse_dex_lifetime(&dex).is_some());
}
