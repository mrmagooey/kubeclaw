//! Pure decision functions of the e2e support code, tested without a cluster (docs/specs/2026-10-27-v2-test-speed.md section 8).
use support::{
    adopt_needs_settle, current_exe_stem, exe_stem_of, is_backend_owner, keyring_adoption, should_heal, BringUpReason, KeyringDecision, RolloutStatus,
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
