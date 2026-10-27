//! Pure decision functions of the e2e support code, tested without a cluster (docs/specs/2026-10-27-v2-test-speed.md section 8).
use support::{keyring_adoption, BringUpReason, KeyringDecision, RolloutStatus};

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
