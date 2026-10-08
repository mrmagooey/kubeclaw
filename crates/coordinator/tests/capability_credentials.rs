//! G6b (docs/specs/2026-10-08-v2-capability-credentials.md): third-party credentials through the workload-identity
//! exchange. Task 3 holds only the wiring guard; the integration suite follows in Task 4.

/// `main` must hand the gateway the catalog it loaded (SD3). A gateway built without `with_catalog` withholds every
/// declared credential `not_in_catalog` and nothing fails loudly, so this is pinned at the source. (The e2e proves it
/// end to end against a real cluster; this guard fails the build in seconds.)
#[test]
fn main_wires_the_startup_catalog_into_the_gateway() {
    let main = include_str!("../src/bin/kubeclaw-coordinator.rs");
    let at = main
        .find("GatewayState::try_new(")
        .expect("main builds the gateway state");
    // The `let gateway_state = Arc::new( ... );` statement closes with this line.
    let end = at + main[at..].find("\n    );\n").expect("the statement ends");
    let chain = &main[at..end];
    assert!(
        chain.contains(".with_catalog(Arc::new(catalog.clone()))"),
        "the gateway builder chain must call .with_catalog(Arc::new(catalog.clone())): {chain}"
    );
}
