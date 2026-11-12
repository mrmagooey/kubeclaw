//! The registration documentation must name every audited reason code and the key caveats, so the docs
//! cannot drift from `registration_policy::RefusalReason::code` and `registration.rs`.
use kubeclaw_store::registration_policy::RefusalReason;

fn read(rel: &str) -> String {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(rel);
    std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("reading {}: {e}", p.display()))
}

#[test]
fn install_documents_every_reason_code_and_every_caveat() {
    let install = read("../../docs/INSTALL.md");
    let section = install
        .split("### Controlling registration")
        .nth(1)
        .expect("INSTALL.md needs a 'Controlling registration' section");
    let section = section.split("\n### ").next().unwrap();
    for code in [
        RefusalReason::RegistrationClosed,
        RefusalReason::GroupMismatch,
        RefusalReason::DomainMismatch,
        RefusalReason::EmailUnverified,
        RefusalReason::PendingCap,
    ]
    .map(RefusalReason::code)
    .into_iter()
    .chain([
        kubeclaw_coordinator::registration::REGISTRATION_PENDING,
        kubeclaw_coordinator::registration::USER_PENDING,
        kubeclaw_coordinator::registration::USER_DISABLED,
        kubeclaw_coordinator::registration::USER_STATUS_UNKNOWN,
    ]) {
        assert!(
            section.contains(&format!("| `{code}` |")),
            "INSTALL.md registration section must document the audit reason `{code}` in its table"
        );
    }
    for needle in [
        "allowed_groups",
        "allowed_email_domains",
        "pending_max",
        "email_verified",
        "break-glass",
        "groups` claim",
        "case-sensitive",
        "kubeclaw-admin registration set",
        "kubeclaw-admin users approve",
        "Existing accounts are never re-evaluated",
        "refuses a never-seen subject and writes no row",
        "holds the user as `pending`",
        "unknown sender is the anonymous principal",
        "NULL for users that pre-date",
        "generic `identity_invalid`",
        "disable;from=pending",
        "per coordinator process",
        "registration:oidc:",
        "--created-after",
        "the generic 401 on admin OIDC login",
    ] {
        assert!(
            section.contains(needle),
            "INSTALL.md registration section must mention `{needle}`"
        );
    }
}

#[test]
fn admin_api_documents_the_user_not_pending_and_user_pending_codes() {
    let api = read("../../docs/ADMIN-API.md");
    for code in ["user_not_pending", "user_pending"] {
        assert!(api.contains(&format!("409 {code}")), "ADMIN-API.md must document `409 {code}`");
    }
}

#[test]
fn install_first_sign_in_points_at_the_registration_section() {
    let install = read("../../docs/INSTALL.md");
    assert!(install.contains("This is the `open` mode; see Controlling registration"));
}

#[test]
fn the_adapter_guide_tells_adapters_how_to_render_identity_invalid() {
    let guide = read("../../docs/channel-adapter-guide.md");
    assert!(guide.contains("sign-in refused - contact your administrator"));
    assert!(guide.contains("awaiting approval"));
}

#[test]
fn the_changelog_records_the_feature_under_0_1_0() {
    let log = read("../../CHANGELOG.md");
    let v010 = log.split("## [0.1.0]").nth(1).expect("[0.1.0] section");
    assert!(
        v010.contains("registration policy"),
        "CHANGELOG [0.1.0] needs a registration policy entry"
    );
}

#[test]
fn project_state_records_the_risks_and_deferred_items() {
    let ps = read("../../docs/PROJECT-STATE.md");
    let sec = ps
        .split("### From the registration policy")
        .nth(1)
        .expect("PROJECT-STATE.md needs a registration policy subsection");
    let sec = sec.split("\n## ").next().unwrap();
    for needle in ["Bulk disable", "per-issuer", "configurable groups claim", "notifications", "per process", "advisory lock"] {
        assert!(sec.contains(needle), "PROJECT-STATE registration subsection must mention `{needle}`");
    }
}

#[test]
fn admin_api_calls_a_non_numeric_pending_max_a_generic_4xx() {
    let api = read("../../docs/ADMIN-API.md");
    assert!(api.contains("a non-numeric `pending_max`"));
    assert!(!api.contains("a non-integer `pending_max`"));
}
