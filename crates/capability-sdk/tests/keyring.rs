//! Key-ring file tests moved from `kubeclaw-broker`'s `token` module (they need only SDK items).
#![cfg(feature = "mint")]

use kubeclaw_capability_sdk::KeyRing;

#[test]
fn loading_a_world_readable_keyring_file_is_refused() {
    use std::os::unix::fs::PermissionsExt;

    let ring = KeyRing::generate("k1");
    let path =
        std::env::temp_dir().join(format!("kubeclaw-keyring-test-{}.json", std::process::id()));
    std::fs::write(&path, ring.to_json().unwrap()).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

    let err = KeyRing::load(&path).expect_err("a world-readable keyring file must be refused");
    assert!(err.to_string().contains("world-readable"));

    std::fs::remove_file(&path).unwrap();
}

#[test]
fn loading_a_group_readable_keyring_file_is_accepted() {
    // Pins the property that stops someone reverting to the old
    // `mode & 0o077 != 0` check and silently forcing the broker back
    // onto root: a Kubernetes Secret volume is always root-owned, so
    // group-read (via `fsGroup`) is the *only* way a non-root container
    // can read this file at all. Rejecting it here would make non-root
    // operation impossible again.
    use std::os::unix::fs::PermissionsExt;

    let ring = KeyRing::generate("k1");
    let path = std::env::temp_dir().join(format!(
        "kubeclaw-keyring-test-group-readable-{}.json",
        std::process::id()
    ));
    std::fs::write(&path, ring.to_json().unwrap()).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o440)).unwrap();

    KeyRing::load(&path).expect("a group-readable (0440) keyring file must be accepted");

    std::fs::remove_file(&path).unwrap();
}
