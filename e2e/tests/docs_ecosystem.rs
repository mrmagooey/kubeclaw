//! Docs gate for the extension ecosystem (spec `docs/specs/2026-12-01-v2-extension-sdk.md` section 14 item 5): the ecosystem
//! table (docs/ECOSYSTEM.md) parses, the JOSE recipe of capability guide 5b is pinned verbatim and relies only on JWKS fields the code serves, the
//! versioning policy and the `rev =` to `tag =` section exist, the scenario row and the changelog headings are in place, and risks
//! 429-433 are recorded. No cluster: string presence in the shipped docs.
mod support_docs;
use support_docs::{
    assert_changelog_mentions, assert_mentions, assert_risk_exists, assert_scenario_status,
    normalise, read_norm, read_raw,
};

/// The release state the docs claim, read from the `## [0.1.0]` CHANGELOG heading: `- unreleased` (nobody has tagged) or a date
/// `- YYYY-MM-DD` (tagged). Every other tag-time statement must agree with it; `docs/RELEASING.md` lists the edits. Anything else
/// (a malformed heading, a date with text still saying "not tagged") fails here or in the tests that call this.
fn release_is_tagged() -> bool {
    let log = read_raw("CHANGELOG.md");
    let heading = log
        .lines()
        .find(|l| l.starts_with("## [0.1.0]"))
        .expect("the [0.1.0] heading");
    if heading == "## [0.1.0] - unreleased" {
        return false;
    }
    let date = heading
        .strip_prefix("## [0.1.0] - ")
        .unwrap_or_else(|| panic!("unexpected [0.1.0] heading {heading:?}"));
    let b = date.as_bytes();
    assert!(
        b.len() == 10
            && b.iter().enumerate().all(|(i, c)| if i == 4 || i == 7 {
                *c == b'-'
            } else {
                c.is_ascii_digit()
            }),
        "the [0.1.0] heading must end in '- unreleased' or a date YYYY-MM-DD, got {heading:?}"
    );
    true
}

/// `doc` must not contain any of `needles` (the pre-tag wording once the release is tagged, and the reverse).
fn assert_absent(name: &str, doc: &str, needles: &[&str]) {
    for n in needles {
        assert!(
            !doc.contains(n),
            "{name} still says {n:?}, which contradicts the CHANGELOG [0.1.0] heading (docs/RELEASING.md lists the tag-time edits)"
        );
    }
}

/// The rows (cells, trimmed) of the first markdown table that follows `heading` in `doc`.
fn table_after(doc: &str, heading: &str) -> Vec<Vec<String>> {
    let at = doc
        .find(heading)
        .unwrap_or_else(|| panic!("no heading {heading:?}"));
    doc[at..]
        .lines()
        .skip(1)
        .skip_while(|l| !l.starts_with('|'))
        .take_while(|l| l.starts_with('|'))
        .map(|l| {
            l.trim()
                .trim_matches('|')
                .split('|')
                .map(|c| c.trim().to_string())
                .collect()
        })
        .collect()
}

#[test]
fn the_readme_ecosystem_table_parses_and_every_row_has_a_pin_and_a_status() {
    let eco = read_raw("docs/ECOSYSTEM.md");
    let rows = table_after(&eco, "# Ecosystem and compatibility");
    assert_eq!(
        rows[0],
        [
            "Repository",
            "Purpose",
            "Remote",
            "Core pin",
            "Contract and status"
        ],
        "the header row of the ecosystem table changed"
    );
    assert!(
        rows[1]
            .iter()
            .all(|c| c.chars().all(|ch| ch == '-' || ch == ':' || ch == ' ')),
        "no separator row"
    );
    let body = &rows[2..];
    assert!(
        body.len() >= 6,
        "the ecosystem table lost rows: {}",
        body.len()
    );
    for row in body {
        assert_eq!(
            row.len(),
            5,
            "a row of the ecosystem table has {} cells: {row:?}",
            row.len()
        );
        assert!(
            row.iter().all(|c| !c.is_empty()),
            "a row has an empty cell: {row:?}"
        );
        let remote = &row[2];
        assert!(
            remote.starts_with("https://") || remote == "not yet on GitHub",
            "the remote of {} is neither an https URL nor `not yet on GitHub`: {remote}",
            row[0]
        );
    }
    assert_mentions(
        "docs/ECOSYSTEM.md",
        &normalise(&eco),
        &["no satellite below has been migrated to them yet"],
    );
    let norm = normalise(&read_raw("README.md"));
    assert_mentions(
        "README.md",
        &norm,
        &[
            "| `crates/capability-sdk` |",
            "| `crates/channel-sdk` |",
            "| `CHANGELOG.md` | Changes to the published artifacts: contract, harnesses, SDKs |",
        ],
    );
}

#[test]
fn the_versioning_policy_is_in_the_guide_and_the_readme() {
    let guide = read_norm("docs/channel-adapter-guide.md");
    assert_mentions(
        "docs/channel-adapter-guide.md",
        &guide,
        &[
            "**State today:",
            "One tag `vX.Y.Z` is the version of every published artifact: `kubeclaw-proto`",
            "the two SDK crates (`kubeclaw-capability-sdk`, `kubeclaw-channel-sdk`) and the two conformance harnesses.",
            "Nothing is published to crates.io: consume a tag with `git = ..., tag = \"vX.Y.Z\"`.",
            "**SDK crates**: a removed or changed public Rust item (type, function, field, trait, feature name, or an MSRV raise); items marked `#[doc(hidden)]` are not public API.",
            "the tool and manifest contracts have no harness coverage that guarantees it, so read `CHANGELOG.md` before upgrading.",
            "adapters and capabilities must ignore unknown fields, frames, `oneof` variants, claims and enum values.",
            "### Moving from `rev =` to `tag =`",
            "Replace `rev = \"<sha>\"` by `tag = \"v0.1.0\"` in every `kubeclaw-*` git dependency.",
            "Move a hand-rolled `VerifyingKeyRing` copy or `jsonwebtoken` verification onto `kubeclaw-capability-sdk`",
            "**The channel SDK.** The channel SDK (`kubeclaw-channel-sdk`) runs the coordinator link; `reference/channel-webhook` and `reference/channel-device` use it",
        ],
    );
    let tagged = release_is_tagged();
    let untagged_guide = [
        "**State today: no release has been tagged.**",
        "The first release, `0.1.0`, is prepared:",
        "Tagging and publishing it (`scripts/release.sh 0.1.0 --publish`) is the maintainer's act and has not happened.",
        "**Pin a commit with `rev = \"<sha>\"` until it does**; from then on pin the tag.",
    ];
    let untagged_readme = [
        "No release has been tagged yet",
        "`0.1.0` is prepared (`CHANGELOG.md` `[0.1.0]`, `scripts/release.sh 0.1.0` dry run); tagging it is the maintainer's act.",
    ];
    if tagged {
        assert_absent("docs/channel-adapter-guide.md", &guide, &untagged_guide);
        assert_absent("README.md", &read_norm("README.md"), &untagged_readme);
    } else {
        assert_mentions("docs/channel-adapter-guide.md", &guide, &untagged_guide);
        assert_mentions("README.md", &read_norm("README.md"), &untagged_readme);
    }
    let readme = read_norm("README.md");
    assert_mentions(
        "README.md",
        &readme,
        &[
            "**Versioning.** One tag versions every published artifact: `kubeclaw-proto`, `kubeclaw-capability-sdk`, `kubeclaw-channel-sdk` and the two conformance harnesses.",
            "how to move from `rev =` to `tag =` are in `docs/channel-adapter-guide.md` section 17.",
        ],
    );
}

const JOSE_BLOCK: &str = r#"import { createRemoteJWKSet, jwtVerify } from "jose";
const jwks = createRemoteJWKSet(new URL(`${process.env.KUBECLAW_BROKER_URL}/keys.jwks`));
export async function verifyIdentity(token: string, capabilityName: string) {
  const { payload } = await jwtVerify(token, jwks, { audience: capabilityName, algorithms: ["EdDSA"], clockTolerance: 0 });
  if (payload.typ !== "identity") throw new Error("not an identity token");
  return payload; // sub, channel_instance, conversation_ref, purpose, ... (the claims table above)
}"#;

#[test]
fn the_jose_recipe_is_pinned_verbatim_and_relies_only_on_served_jwks_fields() {
    let guide = read_norm("docs/capability-author-guide.md");
    assert_mentions(
        "docs/capability-author-guide.md",
        &guide,
        &[
            "### Verifying with a stock JOSE library (TypeScript)",
            &normalise(JOSE_BLOCK),
            "The remote set refetches on an unknown `kid` (jose's cooldown applies)",
            "A tool Job passes `tool:<name>` as the audience",
            "A `purpose` claim must be fenced by the caller",
            "`KeyClient::verify_with_refresh` (feature `fetch`)",
            "The `mint` feature is a signing key ring for tests and the conformance harness; an author does not need it",
        ],
    );
    // The recipe verifies EdDSA tokens against a JWK Set: the fields jose reads (`kty`, `crv`, `kid`, `x`) must be the ones the
    // broker really serves, in its own test and in the SDK's pinned vector.
    let proxy = read_raw("crates/broker/src/proxy.rs");
    let at = proxy
        .find("fn keys_jwks_serves_the_same_ring_as_keys_including_after_rotation")
        .expect("the broker's JWKS test moved: update this pin");
    let test = &proxy[at..proxy.len().min(at + 4000)];
    for field in ["\"kid\"", "\"x\"", "\"crv\"", "\"kty\""] {
        assert!(
            test.contains(&format!("jwk[{field}]")),
            "the broker's JWKS test no longer reads {field}"
        );
    }
    let vector = read_raw("crates/capability-sdk/tests/identity.rs");
    for needle in [
        "\"kty\":\"OKP\"",
        "\"crv\":\"Ed25519\"",
        "\"kid\":\"k1\"",
        "\"x\":\"",
        "\"alg\":\"EdDSA\"",
    ] {
        assert!(
            vector.contains(needle),
            "the SDK's JWKS vector lacks {needle}"
        );
    }
}

#[test]
fn the_capability_guides_point_at_the_sdk() {
    assert_mentions(
        "docs/capability-server-guide.md",
        &read_norm("docs/capability-server-guide.md"),
        &[
            "**Use the SDK.** A Rust author depends on `kubeclaw-capability-sdk` with `features = [\"fetch\"]`",
            "A TypeScript author verifies against `GET {broker_url}/keys.jwks` with the stock `jose` block",
        ],
    );
    assert_mentions(
        "docs/capability-author-guide.md",
        &read_norm("docs/capability-author-guide.md"),
        &[
            "The crate depends on `kubeclaw-capability-sdk` (feature `mint`), not on the broker",
            "`VerifyingKeyRing::verify_lifecycle` is that fence for the lifecycle hooks",
            "`LifecycleArgs`",
            "Always rotate under a new `kid`: a key re-issued under an existing `kid` is not picked up until restart.",
            "`verify_any_purpose_with_refresh` is for body-fencing proxies only (the auth-proxy is the one consumer)",
            "`verify_any_purpose_with_refresh` (any `purpose`) applies ONLY to `initialize`, `tools/list`, `notifications/*` and the `DELETE /mcp` that ends a session",
            "The lifecycle hooks use `Purpose::Lifecycle`, the task hook uses `Purpose::TaskEvent`, and everything else is strict",
            "`crates/capability-sdk/examples/minimal_capability.rs`",
            "`HookMeta::drop_rich` and `Content::resource_link`",
            "The SDK does this for you: use the strict verifier for tool calls",
        ],
    );
    assert!(
        !read_norm("docs/capability-author-guide.md").contains("hand-roll the fence"),
        "the guide must not tell authors to hand-roll the purpose fence"
    );
}

#[test]
fn the_guide_quotes_the_compiled_example_verbatim() {
    let guide = read_raw("docs/capability-author-guide.md");
    let example = read_raw("crates/capability-sdk/examples/minimal_capability.rs");
    for line in [
        "Choice::Strict => app.keys.verify_with_refresh(token, app.audience).await,",
        "let (choice, tool) = match &parsed {",
        "Err(_) => (Choice::Strict, None),",
        "HookResult::veto(\"that word is not allowed here\")",
        "HookResult::text(format!(\"turn kind: {:?}\", args.turn_kind))",
    ] {
        assert!(
            example.contains(line),
            "the example lost the quoted line {line}"
        );
        assert!(
            guide.contains(line),
            "the guide lost the quoted line {line}"
        );
    }
}

#[test]
fn the_scenario_row_agrees_with_the_release_state() {
    let name = "Extension ecosystem (release tags, SDK)";
    let doc = read_norm("docs/scenario-gaps.md");
    if release_is_tagged() {
        // After the tag the user may flip the row to present, or keep it partial for other remaining items; it must no longer
        // claim the tag is still to do.
        let raw = read_raw("docs/scenario-gaps.md");
        let status = support_docs::scenario_status(&raw, name).expect("the scenario row");
        assert!(
            status == "partial" || status == "present",
            "row {name:?} has status {status:?}, expected partial or present"
        );
        assert_absent(
            "docs/scenario-gaps.md",
            &doc,
            &["tag and publish v0.1.0", "the maintainer's release act"],
        );
    } else {
        assert_scenario_status(name, "partial");
        assert_mentions(
            "docs/scenario-gaps.md",
            &doc,
            &[
                // The tag is the maintainer's act: nobody else may claim it done.
                "tag and publish v0.1.0",
                "the maintainer's release act",
            ],
        );
    }
    assert_mentions(
        "docs/scenario-gaps.md",
        &doc,
        &["two of seven reference channel adapters use the channel SDK"],
    );
}

#[test]
fn the_changelog_leads_with_consumers_and_keeps_an_operator_section() {
    let log = read_raw("CHANGELOG.md");
    let unreleased = log.find("## [Unreleased]").expect("[Unreleased]");
    let release = log.find("## [0.1.0]").expect("[0.1.0]");
    let consumers = log
        .find("### Consumers: contract, harnesses, SDKs")
        .expect("### Consumers");
    let operator = log
        .find("### Operator changes")
        .expect("### Operator changes");
    assert!(
        unreleased < release && release < consumers && consumers < operator,
        "CHANGELOG headings out of order"
    );
    // `- unreleased` until the maintainer tags (the date is set then); a dated heading must come with the "Not tagged yet"
    // paragraph removed (release.sh --publish refuses both leftovers).
    let section = &log[release..operator];
    if release_is_tagged() {
        assert!(
            !section.contains("Not tagged yet"),
            "the [0.1.0] heading is dated but the section still says 'Not tagged yet'"
        );
    } else {
        assert!(
            section.contains("Not tagged yet"),
            "the [0.1.0] heading says unreleased but the 'Not tagged yet' paragraph is gone (set the date at tag time)"
        );
    }
    let stub = &log[unreleased..release];
    assert!(
        // Short: a handful of entries may sit here until the next release. N4 task 7 widened the bound from 14 to 30 (the stub was at 13
        // lines; the Envoy component, chart option, e2e profile and env-variable lines add about a dozen). The capability run approvals work widened it from 30 to 40 (five entries); the background-run fixes widened it from 40 to 50 (five entries); the long-running tools work widened it from 50 to 60 (seven entries); the per-task network policies work widened it from 60 to 70 (three entries); the security fixes widened it from 70 to 100 (about a dozen entries and a Security section); the guard coverage work widened it from 100 to 110 (six entries). The secret channel gate and the speaker labels work together widened it from 110 to 120 (the two merged); the broker resilience work then widened it from 120 to 130 (its changelog entries); the task listing work then widened it from 130 to 140 (its API, SDK and Changed entries); the capability notices work then widened it from 140 to 150 (its flag, command, route, SDK and migration entries). The nested result guards work then widened it from 150 to 160 (its input members, counter, Changed and upgrade note entries). The tool result ids and round-trip limit work then widened it from 160 to 170 (its three Changed entries). The run file export work then widened it from 170 to 180 (its five Added entries). A bundle of ten small operator and API changes then widened it from 180 to 195 (about ten entries).
        stub.lines().count() < 195,
        "[Unreleased] must stay a short stub until the next change"
    );
    assert_mentions(
        "CHANGELOG.md",
        &normalise(&log[release..operator]),
        &[
            "`kubeclaw-capability-sdk` (`crates/capability-sdk`)",
            "`kubeclaw-channel-sdk` (`crates/channel-sdk`)",
            "Additive: thinking",
            "Additive: channel output",
        ],
    );
}

#[test]
fn project_state_has_risks_429_to_433_and_the_sdk_entry() {
    for n in (429..=433).chain([450, 451, 452]) {
        assert_risk_exists(n);
    }
    let doc = read_norm("docs/PROJECT-STATE.md");
    assert_mentions(
        "docs/PROJECT-STATE.md",
        &doc,
        &[
            "| **Extension SDK** |",
            "the maintainer runs `scripts/release.sh 0.1.0 --publish`",
            "consumed by one vehicle and the example",
            "`capability-echo` parses its lifecycle hooks and `on_tool_call` arguments with them",
            "A key re-issued under an existing `kid` is not picked up until restart.",
            "mitigated only by operator convention (always rotate under a new `kid`, capability guide 5b), not by code",
            "| **SDK adoption (remediation R3b-1)** |",
            "| **Release tooling and Helm chart (remediation R3b-2)** |",
            "**`CHART_E2E_OK` on 2026-12-02**",
            "451. **The chart is the base install of one release per namespace, and `helm upgrade` reverts in-place edits.**",
            "452. **The bootstrap hook has limits.**",
            "| Token minting/verification | `crates/broker/src/token.rs` (broker tokens, the `KeyRing` newtype), `crates/capability-sdk`",
        ],
    );
}

#[test]
fn the_changelog_names_the_sdk_adoption_security_fix() {
    assert_changelog_mentions(&[
        "SECURITY FIX (remediation R3b-1",
        "`capability-summarise` and `capability-external` now refuse probe, lifecycle and task_event tokens on `tools/call`",
        "always rotate under a new `kid` (risk 450)",
        "401, not 400, to a malformed body with no token",
        "unknown methods (`ping`, `resources/list` and the like) now need a token with no `purpose`",
        "requires `occurred_at`",
        "`KeyClient::load`",
        "`HookMeta::drop_rich`",
        "`Content::resource_link`",
        "`crates/capability-sdk/examples/minimal_capability.rs`",
    ]);
}

#[test]
fn release_and_chart_docs_are_pinned() {
    let install = read_norm("docs/INSTALL.md");
    assert_mentions(
        "docs/INSTALL.md",
        &install,
        &[
            "## Install with Helm",
            "the Helm chart ([Install with Helm](#install-with-helm)) offers an opt-in post-install hook that seeds the admin from a Secret you create (still no default credential)",
            "It is opt-in: with the value empty there is no hook and no default admin credential",
            "**One release per namespace.**",
            "The operator tools image `kubeclaw-operator` carries `kubeclaw-admin` and `kubeclaw-store` and has no default entrypoint",
        ],
    );
    assert!(
        !install.contains("No Helm chart"),
        "docs/INSTALL.md must not say there is no Helm chart"
    );
    let chart = read_norm("charts/kubeclaw/README.md");
    assert_mentions(
        "charts/kubeclaw/README.md",
        &chart,
        &[
            "`postgres-credentials`",
            "`broker-credentials`",
            "`broker-signing-key`",
            "**One release per namespace.**",
            "`--wait`",
        ],
    );
    assert_changelog_mentions(&[
        "remediation R3b-2",
        "The Helm chart `charts/kubeclaw`",
        "**Behaviour change (maintainer):** `RELEASE_REMOTE` now defaults to `origin`",
        "the `kubeclaw-operator` image has a neutral entrypoint",
        "Still unmet: published images",
    ]);
}
