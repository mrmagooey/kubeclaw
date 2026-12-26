//! Test kit for decision tests: an `AppState` shaped like the one `connect::spawn_test_broker_with` builds, with the
//! secret store injectable (a counting store asserts read counts) and public and dynamic egress built on the same
//! resolver.

use std::sync::Arc;

use crate::catalog::{Catalog, CatalogEntry};
use crate::connect::{Resolver, TunnelConcurrency};
use crate::proxy::AppState;
use crate::secrets::SecretStore;
use crate::token::KeyRing;
use crate::{DynamicEgress, PublicEgress};

/// Builds the state a decision test hands to `DecisionCtx::new`.
#[doc(hidden)]
pub fn state(
    entries: Vec<CatalogEntry>,
    keyring: KeyRing,
    resolver: Arc<dyn Resolver>,
    secrets: Arc<dyn SecretStore>,
) -> Arc<AppState> {
    state_with_ranges(entries, &[], keyring, resolver, secrets)
}

/// [`state`] with declared internal ranges (a catalog with a Range entry needs at least one).
#[doc(hidden)]
pub fn state_with_ranges(
    entries: Vec<CatalogEntry>,
    internal_ranges: &[ipnet::Ipv4Net],
    keyring: KeyRing,
    resolver: Arc<dyn Resolver>,
    secrets: Arc<dyn SecretStore>,
) -> Arc<AppState> {
    let catalog = Catalog { entries };
    let public =
        PublicEgress::new(&catalog, internal_ranges, None, None, resolver.clone()).unwrap();
    let dynamic = DynamicEgress::new(None, internal_ranges, None, None, resolver.clone()).unwrap();
    let (http_builder, static_pins) = crate::proxy::hardened_client_builder_pinned(&[], None);
    Arc::new(AppState {
        catalog: catalog.into_servable(internal_ranges, None).unwrap(),
        keyring,
        secrets,
        http: http_builder.build().unwrap(),
        static_pins,
        internal_ranges: internal_ranges.to_vec(),
        api_server: None,
        resolver,
        tunnel_concurrency: Arc::new(TunnelConcurrency::default()),
        tunnel_idle_timeout: super::timeouts::PIPE_IDLE,
        ws_concurrency: Arc::new(TunnelConcurrency::default()),
        public_connect_concurrency: Arc::new(TunnelConcurrency::default()),
        ws_tls_config: crate::websocket::production_client_config(),
        dynamic: Some(Arc::new(dynamic)),
        public: Some(Arc::new(public)),
        job_gate: Arc::new(crate::decision::JobGate::test_bypass()),
    })
}

/// Replaces the gate of a state no one else holds yet (the tests that exercise the real gate).
#[doc(hidden)]
pub fn with_gate(mut state: Arc<AppState>, gate: crate::decision::JobGate) -> Arc<AppState> {
    Arc::get_mut(&mut state)
        .expect("the state is not shared yet")
        .job_gate = Arc::new(gate);
    state
}
