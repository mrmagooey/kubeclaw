//! Docs gate for activity (the live, signed-in view of turns). No cluster: string presence in the shipped docs,
//! whitespace-normalised.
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
fn admin_api_documents_activity() {
    assert_mentions(
        "ADMIN-API.md",
        &read_norm("docs/ADMIN-API.md"),
        &[
            "## Activity",
            "GET /v1/activity/turns",
            "GET /v1/activity/turns/:turn_id",
            "GET /v1/activity/events",
            "session_required",
            "activity_disabled",
            "too_many_streams",
            "Last-Event-ID",
            "session_expired",
            "`activity_detail`",
            "`detail_dropped`",
        ],
    );
}

#[test]
fn install_documents_activity_knobs() {
    assert_mentions(
        "INSTALL.md",
        &read_norm("docs/INSTALL.md"),
        &[
            "KUBECLAW_ACTIVITY",
            "KUBECLAW_ACTIVITY_RETENTION_SECS",
            "Operating activity",
            "`activity_members`",
        ],
    );
}

#[test]
fn project_state_has_risks_390_to_394() {
    let doc = read_norm("docs/PROJECT-STATE.md");
    let risks: [&str; 5] = [
        "390. Activity is per process (one replica); a restart loses every buffer.",
        "391. Background-task settles from store-layer sweeps, principal disable and capability removal are not reported; the UI says \"outcome not reported here\".",
        "392. Detail text (arguments, results, rationale) is untrusted and unscrubbed; operators redact with `on_tool_result` guards; admins reading it are audited once per turn.",
        "393. Under memory pressure detail of live turns is stripped oldest first (`detail_dropped`).",
        "394. Status-level admin viewing of other users' turns is not audited (as `/admin/turns`).",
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
