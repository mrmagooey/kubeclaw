//! Keyring adoption against the live cluster (docs/specs/2026-10-27-v2-test-speed.md D7): a second adopt-or-bring-up leaves the
//! broker and coordinator pods alone, and a removed marker forces a real bring-up that re-establishes it. The Secret's data is never read
//! into an output or an assertion message; only pod UIDs and the marker's presence are compared.
use anyhow::Result;
use std::sync::Mutex;
use support::{adopt_or_bring_up, ensure_control_plane, kubectl, BringUpReason, KeyringDecision, KEYRING_MARKER, NAMESPACE};

mod support;

/// Both tests flip the shared cluster's marker and pods: serialise them so the file is safe without `--test-threads=1`.
static CLUSTER: Mutex<()> = Mutex::new(());

/// A fingerprint of the ring (its JSON, hashed): compared, never printed.
fn fingerprint(r: &kubeclaw_broker::KeyRing) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    r.to_json().expect("ring serialises").hash(&mut h);
    h.finish()
}

/// The Secret's ring, parsed in memory only.
fn secret_fingerprint() -> Result<u64> {
    use base64::Engine;
    let b64 = kubectl(&["-n", NAMESPACE, "get", "secret", "broker-signing-key", "-o", "jsonpath={.data.keyring\\.json}"])?;
    let bytes = base64::engine::general_purpose::STANDARD.decode(b64.trim()).map_err(|_| anyhow::anyhow!("the Secret data did not decode"))?;
    let ring = kubeclaw_broker::KeyRing::from_json(&String::from_utf8(bytes).map_err(|_| anyhow::anyhow!("the Secret data was not UTF-8"))?)
        .map_err(|_| anyhow::anyhow!("the Secret data did not parse"))?;
    Ok(fingerprint(&ring))
}

fn pod_uids() -> Result<String> {
    let mut all = Vec::new();
    for app in ["broker", "coordinator"] {
        let uids = kubectl(&["-n", NAMESPACE, "get", "pods", "-l", &format!("app={app}"), "-o", "jsonpath={.items[*].metadata.uid}"])?;
        all.push(format!("{app}:{}", uids.trim()));
    }
    Ok(all.join(" "))
}

fn secret_marker() -> Result<String> {
    let path = format!("jsonpath={{.metadata.annotations.{}}}", KEYRING_MARKER.replace('.', "\\."));
    Ok(kubectl(&["-n", NAMESPACE, "get", "secret", "broker-signing-key", "-o", &path])?.trim().to_string())
}

#[test]
fn a_second_adopt_or_bring_up_adopts_and_leaves_both_pods_alone() -> Result<()> {
    let _g = CLUSTER.lock().unwrap_or_else(|e| e.into_inner());
    ensure_control_plane()?;
    adopt_or_bring_up()?; // whatever the state was, it is consistent afterwards
    let before = pod_uids()?;
    let (ring, decision) = adopt_or_bring_up()?;
    assert_eq!(decision, KeyringDecision::Adopt, "the cluster was just made consistent");
    assert_eq!(fingerprint(&ring), secret_fingerprint()?, "adopted ring differs from the Secret's");
    assert_eq!(pod_uids()?, before, "adopting must not restart the broker or the coordinator");
    assert!(!secret_marker()?.is_empty());
    Ok(())
}

#[test]
fn a_removed_marker_forces_a_full_bring_up_that_restores_it() -> Result<()> {
    let _g = CLUSTER.lock().unwrap_or_else(|e| e.into_inner());
    ensure_control_plane()?;
    adopt_or_bring_up()?;
    let before = pod_uids()?;
    kubectl(&["-n", NAMESPACE, "annotate", "secret", "broker-signing-key", &format!("{KEYRING_MARKER}-")])?;
    assert!(secret_marker()?.is_empty(), "the marker must be gone before the call under test");
    let (_ring, decision) = adopt_or_bring_up()?;
    assert_eq!(decision, KeyringDecision::BringUp(BringUpReason::NoMarker));
    assert_ne!(pod_uids()?, before, "a bring-up replaces the pods");
    assert!(!secret_marker()?.is_empty(), "the marker is re-established");
    let (ring, again) = adopt_or_bring_up()?;
    assert_eq!(again, KeyringDecision::Adopt, "and the very next call adopts it");
    assert_eq!(fingerprint(&ring), secret_fingerprint()?, "adopted ring differs from the Secret's");
    Ok(())
}
