//! Key-ring file tests moved from `kubeclaw-broker`'s `token` module (they need only SDK items).
#![cfg(feature = "mint")]

use std::os::unix::fs::PermissionsExt;

use kubeclaw_capability_sdk::KeyRing;

/// A keyring file at `mode` in a fresh temp dir (removed with the returned guard).
fn keyring_file(mode: u32) -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("keyring.json");
    std::fs::write(&path, KeyRing::generate("k1").to_json().unwrap()).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
    (dir, path)
}

#[test]
fn loading_a_world_readable_keyring_file_is_refused() {
    let (_dir, path) = keyring_file(0o644);
    let err = KeyRing::load(&path).expect_err("a world-readable keyring file must be refused");
    assert!(err.to_string().contains("no \"other\" bit"), "{err}");
}

#[test]
fn any_other_bit_is_refused() {
    for mode in [0o644, 0o444, 0o404, 0o441, 0o402, 0o401, 0o606, 0o777] {
        let (_dir, path) = keyring_file(mode);
        let err = KeyRing::load(&path).expect_err(&format!("mode {mode:o} must be refused"));
        assert!(
            err.to_string().contains("no \"other\" bit"),
            "{mode:o}: {err}"
        );
    }
}

#[test]
fn the_permitted_modes_are_accepted() {
    // Pins the property that stops someone forcing the broker back onto root: a Kubernetes Secret volume is always
    // root-owned, so group read (via `fsGroup`) is the only way a non-root container can read this file at all.
    for mode in [0o400, 0o440, 0o600, 0o640, 0o660] {
        let (_dir, path) = keyring_file(mode);
        KeyRing::load(&path).unwrap_or_else(|e| panic!("mode {mode:o} must be accepted: {e}"));
    }
}
