//! Docs gate for the activity roster (conversation membership reported by the adapter). No cluster: string presence in the
//! shipped docs, whitespace-normalised.
use std::path::PathBuf;

fn read_norm(rel: &str) -> String {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("e2e crate has a parent")
        .to_path_buf();
    std::fs::read_to_string(root.join(rel))
        .unwrap_or_else(|e| panic!("reading {rel}: {e}"))
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}
fn assert_mentions(name: &str, doc: &str, needles: &[&str]) {
    let missing: Vec<&&str> = needles.iter().filter(|n| !doc.contains(**n)).collect();
    assert!(missing.is_empty(), "{name} does not mention: {missing:?}");
}

#[test]
fn adapter_guide_documents_the_roster() {
    assert_mentions(
        "channel-adapter-guide.md",
        &read_norm("docs/channel-adapter-guide.md"),
        &[
            "## 6d. Conversation roster",
            "ConversationRoster",
            "conversation_roster",
            "Features.roster",
            "kubeclaw_roster_reports_total",
            "not_attested",
            "adapter_attested",
            "group_policy",
            "1024",
        ],
    );
}

#[test]
fn admin_api_documents_roster_members() {
    assert_mentions(
        "ADMIN-API.md",
        &read_norm("docs/ADMIN-API.md"),
        &[
            "roster",
            "before they joined",
            "tool name",
            "conversation_members_removed",
            "`activity_members`",
        ],
    );
}

#[test]
fn install_documents_roster_knob() {
    assert_mentions(
        "INSTALL.md",
        &read_norm("docs/INSTALL.md"),
        &["KUBECLAW_ROSTER_MAX_AGE_SECS", "300 to 86400", "revocation", "0087"],
    );
}

#[test]
fn project_state_has_risks_395_to_397() {
    let doc = read_norm("docs/PROJECT-STATE.md");
    let risks: [&str; 3] = [
        "395. Conversation membership is asserted by the channel adapter (an `adapter_attested` instance with `group_policy: members`); a compromised or buggy adapter can add anyone it can name to a conversation's roster and so give them status-level viewing of that conversation's turns, and the operator opts in per instance with `output.activity_members`.",
        "396. Roster revocation lag: a member removed from a conversation loses activity viewing immediately when the adapter reports the change; otherwise up to `KUBECLAW_ROSTER_MAX_AGE_SECS` (default 1800 s) after the adapter's last report, and an adapter that stops reporting leaves members in place until that age.",
        "397. Only channel types whose adapter reports a roster have member viewing (no adapter shipped with core reports a roster; the Signal adapter does once released with roster support); every other channel type has no member viewing, and members see turns of the conversation that started before they joined and the tool name of a pending approval in a turn they did not start.",
    ];
    let plain = doc.replace("**", "");
    for r in risks {
        let n = r.split('.').next().unwrap();
        assert!(
            doc.contains(&format!("{n}. **")),
            "docs/PROJECT-STATE.md has no risk entry numbered {n}"
        );
        assert!(plain.contains(r), "docs/PROJECT-STATE.md lacks risk: {r}");
    }
}
