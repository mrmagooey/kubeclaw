//! Source scan: the broker's two gateway routes check their token before any permit. Neither route may take the pre-auth pool ahead of
//! the local token check on the broker-token path.
use std::path::Path;

fn read(rel: &str) -> String {
    std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join(rel)).unwrap()
}

/// The text of `fn name` up to the next top-level item.
fn body_of<'a>(src: &'a str, signature: &str) -> &'a str {
    let start = src.find(signature).unwrap_or_else(|| panic!("{signature}"));
    let rest = &src[start..];
    let end = rest.find("\n}\n").map_or(rest.len(), |e| e + 3);
    &rest[..end]
}

/// Offset of `needle` in `hay`, which must contain it.
fn at(hay: &str, needle: &str) -> usize {
    hay.find(needle)
        .unwrap_or_else(|| panic!("`{needle}` not found in:\n{hay}"))
}

/// Whether `take_pre_auth` appears before `check` in `f`, ignoring comments.
fn pre_auth_before(f: &str, check: &str) -> bool {
    let code: String = f
        .lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n");
    match code.find("take_pre_auth") {
        None => false,
        Some(p) => p < at(&code, check),
    }
}

#[test]
fn the_scan_can_see_a_pre_auth_permit_taken_first() {
    let bad =
        "fn run() {\n    let _p = state.take_pre_auth()?;\n    verify_broker_job_query(t);\n}\n";
    assert!(pre_auth_before(bad, "verify_broker_job_query"));
    let good = "fn run() {\n    verify_broker_job_query(t);\n    // take_pre_auth is not used\n}\n";
    assert!(!pre_auth_before(good, "verify_broker_job_query"));
}

#[test]
fn the_registry_route_takes_no_pre_auth_permit_and_its_pool_only_after_the_binding() {
    let src = read("src/gateway/broker_jobs.rs");
    let f = body_of(&src, "async fn run(");
    assert!(!f.contains("take_pre_auth"), "{f}");
    let verify = at(f, "verify_broker_job_query");
    let binding = at(f, "claims.jid != raw_jid");
    let pool = at(f, "take_route_via(Pool::BrokerJobs");
    assert!(verify < binding && binding < pool, "{f}");
    assert!(
        at(f, "WORKLOAD_CREDENTIAL_HEADERS") < verify,
        "the header refusal stays first"
    );
}

#[test]
fn the_report_route_verifies_its_token_before_any_permit_on_the_broker_path() {
    let src = read("src/gateway/egress_events.rs");
    let f = body_of(&src, "async fn admit(");
    assert!(!pre_auth_before(f, "verify_egress_report"), "{f}");
    let verify = at(f, "verify_egress_report");
    let egress = at(f, "take_route_via(Pool::Egress, 1, VIA)");
    assert!(verify < egress, "{f}");
    assert!(
        at(f, "WORKLOAD_CREDENTIAL_HEADERS") < verify,
        "the header refusal stays first"
    );
    // The flow reader's path keeps the pre-auth permit ahead of its TokenReview.
    assert!(
        at(f, "take_pre_auth") < at(f, "authenticate(state, token)"),
        "{f}"
    );
}
