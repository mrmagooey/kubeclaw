//! Doc pins (docs-as-contract): the adapter guide and operator docs mention every new wire field, code and knob of G7.
fn read(rel: &str) -> String {
    std::fs::read_to_string(format!("{}/../../{rel}", env!("CARGO_MANIFEST_DIR")))
        .unwrap_or_else(|e| panic!("{rel}: {e}"))
}

#[test]
fn the_adapter_guide_documents_every_g7_field_code_and_requirement() {
    let g = read("docs/channel-adapter-guide.md");
    for needle in [
        "adapter_attested",
        "attested-ceiling",
        "conversation_kind",
        "CONVERSATION_KIND_DIRECT",
        "attested_fingerprint",
        "IdentityEvent",
        "KEY_CHANGED",
        "DEVICE_ADDED",
        "DEVICE_REMOVED",
        "needs_relink",
        "group_tools_disabled",
        "identity_needs_relink",
        "link_code_refused",
        "link_code_burned",
        "LINK-XXXX-XXXX-XXXX",
        "kubeclaw/link_device",
        "native_identity_is_stable_account_id",
        "attested_fingerprint_present",
        "conversation_kind_set",
        "ACI",
        "never a phone number",
        "one live instance",
        "treated as ordinary",
        "2 minutes",
    ] {
        assert!(
            g.contains(needle),
            "docs/channel-adapter-guide.md must mention {needle:?}"
        );
    }
    assert!(
        g.contains("| `adapter_attested` | honoured"),
        "the section 10 CANCEL table gains the adapter_attested row"
    );
}

#[test]
fn install_documents_the_attested_ceiling_knob_the_scheme_flip_and_the_operator_tools() {
    let i = read("docs/INSTALL.md");
    for needle in [
        "attested-ceiling",
        "adapter_attested",
        "identity:link",
        "tool:kubeclaw/link_device",
        "identity list --needs-relink",
        "identity clear-relink",
        "--fingerprint",
        "narrow",
        "migration `0033`",
        "re-trusts",
        "pruner interval",
    ] {
        assert!(
            i.contains(needle),
            "docs/INSTALL.md must mention {needle:?}"
        );
    }
}

#[test]
fn the_roadmap_no_longer_says_g7_awaits_a_decision() {
    let r = read("docs/plans/2026-10-04-v2-interface-gaps-roadmap.md");
    assert!(
        !r.contains("awaits the user's"),
        "the G7 status row is stale"
    );
    assert!(
        !r.contains("G7 is a design study, not code"),
        "the ordering sentence is stale"
    );
    assert!(
        r.contains("device-bound-identity"),
        "the G7 rows must point at the implementation"
    );
}

#[test]
fn project_state_lists_risks_233_to_246() {
    let p = read("docs/PROJECT-STATE.md");
    for n in 233..=246 {
        assert!(
            p.contains(&format!("\n{n}. **")),
            "risk {n} missing from docs/PROJECT-STATE.md"
        );
    }
}

#[test]
fn install_and_guide_document_group_policy_members() {
    let i = read("docs/INSTALL.md");
    for needle in [
        "\"group_policy\": \"members\"",
        "group_policy_not_applicable",
        "group_policy is members: in group conversations each sender's tool output is visible to every member of the group",
    ] {
        assert!(i.contains(needle), "INSTALL must mention {needle:?}");
    }
    let g = read("docs/channel-adapter-guide.md")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    for needle in [
        "group_policy: members",
        "set `Inbound.conversation_kind` to GROUP explicitly",
    ] {
        assert!(g.contains(needle), "guide must mention {needle:?}");
    }
}

#[test]
fn project_state_lists_risks_288_to_290() {
    let p = read("docs/PROJECT-STATE.md");
    for n in 288..=290 {
        assert!(
            p.contains(&format!("\n{n}. **")),
            "risk {n} missing from docs/PROJECT-STATE.md"
        );
    }
}

#[test]
fn no_doc_claims_admin_holds_the_link_grants_by_default() {
    // `admin:*` grants the authority to grant, not to invoke: nobody holds `identity:link` by default.
    for rel in [
        "docs/channel-adapter-guide.md",
        "docs/INSTALL.md",
        "docs/specs/2026-10-09-v2-device-bound-identity.md",
    ] {
        let d = read(rel).split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            d.contains("not even `admin`"),
            "{rel} must say nobody, not even admin, holds the link grants"
        );
        assert!(
            !d.contains("except `admin`")
                && !d.contains("but `admin` holds")
                && !d.contains("which holds everything"),
            "{rel} must not claim admin holds the link grants"
        );
    }
}
