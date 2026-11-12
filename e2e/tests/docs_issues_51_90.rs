//! Docs gate for forgejo issues #51-#90. No cluster: string presence in the shipped docs, whitespace-normalised so
//! a re-wrap does not break it. A failure means a documented behaviour (or an accepted risk) was dropped or reworded.

use std::path::PathBuf;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("e2e crate has a parent")
        .to_path_buf()
}

/// Reads a doc and collapses every whitespace run to one space.
fn read_norm(rel: &str) -> String {
    let raw = std::fs::read_to_string(repo_root().join(rel))
        .unwrap_or_else(|e| panic!("reading {rel}: {e}"));
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn assert_mentions(name: &str, doc: &str, needles: &[&str]) {
    let missing: Vec<&&str> = needles.iter().filter(|n| !doc.contains(**n)).collect();
    assert!(missing.is_empty(), "{name} does not mention: {missing:?}");
}

fn fold(s: &str) -> String {
    s.replace('`', "").to_lowercase()
}

fn assert_absent(name: &str, doc: &str, needles: &[&str]) {
    let d = fold(doc);
    let present: Vec<&&str> = needles.iter().filter(|n| d.contains(&fold(n))).collect();
    assert!(
        present.is_empty(),
        "{name} still contains stale text: {present:?}"
    );
}

#[test]
fn install_documents_oidc_lifetimes_audiences_verifier_order_and_startup_probe() {
    let doc = read_norm("docs/INSTALL.md");
    assert_mentions(
        "docs/INSTALL.md",
        &doc,
        &[
            // G1 fixed anchor headings
            "## Operator tools",
            "## Network exposure and listener TLS",
            "### OIDC sign-in through the broker",
            "### OIDC issuer reachability",
            "### OIDC requirements",
            "### First sign-in (auto-provisioning)",
            "## Upgrade notes: verifier ordering, admin OIDC and the startup probe",
            "## Retention",
            "## Upgrading to capability composition (migration 0025)",
            // JWKS lifetime: 10 min fresh, 30 min stale cap
            "The cached key set answers for **10 minutes** from its last fetch",
            "the stale set keeps serving until **30 minutes** after the last good fetch",
            "at most **one refetch per 30 seconds** across all callers",
            // dual audience
            "**`aud` may be an array.**",
            "is therefore valid as an admin login **and** as a channel message",
            "use **two clients and two sign-ins**, one per audience",
            // admin OIDC off
            "**Admin OIDC login that is off answers `501`.**",
            "returns `501` with code `admin_oidc_disabled`",
            // verifier ordering
            "is refused with `400` and code `verifier_not_configured`",
            // startup probe
            "**The coordinator has a `startupProbe`.**",
            "a budget of 5 minutes",
            // deploy/base
            "**`deploy/base` is not installable on its own.**",
        ],
    );
}

#[test]
fn channel_adapter_guide_documents_limits_refs_idempotency_and_open_codes() {
    let doc = read_norm("docs/channel-adapter-guide.md");
    assert_mentions(
        "docs/channel-adapter-guide.md",
        &doc,
        &[
            "### Inbound limits",
            "### Inbound idempotency",
            "## 8a. `oidc_jwt` channels",
            "| `message_too_large` |",
            "| `invalid_conversation_ref` |",
            "262144 bytes (256 KiB)",
            "1 to 512 bytes, no NUL character (`max_conversation_ref_bytes`)",
            "`OutboundEnd.conversation_ref` (field 6) is the same value as the turn's `OutboundStart.conversation_ref`",
            "**Verification comes first (after the size checks above).**",
            "The key is consulted and recorded only after the identity is verified",
            "**The set of codes is open.**",
            "treat an unknown code as an error End like any other",
            "CANCEL is honoured on `none` and `adapter_attested` channels, where `signed_payload` MUST stay empty",
            "An `oidc_jwt` adapter authenticates a person",
        ],
    );
    // Stale wording that earlier drafts carried.
    assert_absent(
        "docs/channel-adapter-guide.md",
        &doc,
        &[
            "live connect session",
            "only honoured on none channels",
            "only honored on none channels",
            "honoured on none channels only",
            "honored on none channels only",
        ],
    );
}

#[test]
fn admin_api_documents_oidc_disabled_kind_filter_and_oidc_usernames() {
    let doc = read_norm("docs/ADMIN-API.md");
    assert_mentions(
        "docs/ADMIN-API.md",
        &doc,
        &[
            "| 501 | `admin_oidc_disabled` |",
            "answered `501` with code `admin_oidc_disabled`, which is not a credentials failure",
            "Its username is `oidc:<issuer>:<sub>`",
            "`username` is `oidc:<issuer>:<sub>`",
            "The optional query parameter `kind=shared` or `kind=per_user` keeps only that kind",
            "prints this list as a bare JSON array",
        ],
    );
}

#[test]
fn project_state_records_accepted_risks_272_to_280() {
    let doc = std::fs::read_to_string(repo_root().join("docs/PROJECT-STATE.md"))
        .expect("reading PROJECT-STATE");
    // Upper bound for the whole 264+ series lives in install_render.rs (asserts no 281).
    for n in 272..=280 {
        assert!(
            doc.lines().any(|l| l.starts_with(&format!("{n}. **"))),
            "docs/PROJECT-STATE.md has no accepted-risk entry numbered {n}"
        );
    }
    let norm = doc.split_whitespace().collect::<Vec<_>>().join(" ");
    assert_mentions(
        "docs/PROJECT-STATE.md",
        &norm,
        &[
            "(#90)", "(#89)", "(#70)", "(#66)", "(#55)", "(#56)", "(#65", "(#79)",
        ],
    );
}

#[test]
fn channel_adapter_guide_pins_what_an_adapter_may_hold_and_serve() {
    let doc = read_norm("docs/channel-adapter-guide.md");
    assert_mentions(
        "docs/channel-adapter-guide.md",
        &doc,
        &[
            "no platform secret in the pod",
            "An adapter must never hold a long-lived platform secret",
            "so the coordinator's copy goes too",
            "An adapter may serve its own user-facing UI.",
            "encrypt refresh tokens at rest",
        ],
    );
}
