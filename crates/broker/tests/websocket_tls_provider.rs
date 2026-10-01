//! D3 W16 fix round 2 #1: regression test proving
//! `websocket::production_client_config` does not depend on some other
//! test having already called `rustls::crypto::*::default_provider()
//! .install_default()` first.
//!
//! This file deliberately installs nothing and calls no other test-only
//! setup. It must stay its own file: `cargo test` compiles every
//! integration test under `crates/broker/tests/` into a separate process,
//! so this is the only way to prove `production_client_config` works in a
//! process where no crypto provider has been installed yet -- which is
//! exactly the situation in the shipped binary, where `main()` never calls
//! `install_default()` either. `tests/proxy.rs` and `tests/websocket_dial.rs`
//! both call `install_default()` in their own (separate) processes, so
//! reusing either of those files here would not exercise the real bug:
//! `rustls::ClientConfig::builder()` (the bare constructor
//! `client_config_from_roots` used before this fix) resolves the
//! process-wide *default* `CryptoProvider` and panics when more than one
//! crypto backend is linked (this workspace links both `ring` and
//! `aws-lc-rs` transitively -- see `Cargo.lock`) and none has been
//! installed yet.

use kubeclaw_broker::websocket::production_client_config;

#[test]
fn production_client_config_succeeds_with_no_crypto_provider_pre_installed() {
    // No `install_default()` call anywhere in this process -- deliberately.
    // If `client_config_from_roots` ever goes back to the bare
    // `rustls::ClientConfig::builder()`, this call panics.
    let _config = production_client_config();
}
