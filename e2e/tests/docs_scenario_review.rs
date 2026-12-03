//! Docs gate for the scenario-review fixes of cycles SR1 and SR3 (`docs/specs/2026-12-03-v2-scenario-review-fixes.md`): the chart values and their
//! texts, the tenant layer, the foreign gateway host guard, the catalog and routing notes, risk 476. No cluster: string presence in the
//! shipped docs, whitespace-normalised.
mod support_docs;
use support_docs::{
    assert_mentions, assert_risk_exists, assert_scenario_status, highest_risk, read_norm, read_raw,
};

#[test]
fn project_state_has_risk_476_and_the_reworded_451_and_462() {
    assert_risk_exists(476);
    assert!(highest_risk(&read_raw("docs/PROJECT-STATE.md")) >= 476);
    assert_mentions(
        "docs/PROJECT-STATE.md",
        &read_norm("docs/PROJECT-STATE.md"),
        &[
            "476. **Each install's DNS ClusterRoles read every pod and Service in the cluster.**",
            "single-namespace mode",
            "`broker-egress-extra`",
            "no live turn is tested through the chart",
            "the chart installs no channel adapter",
            "`kubeclaw.io/metrics-scraper`",
            "the fixed audience `kubeclaw`",
        ],
    );
}

#[test]
fn install_documents_the_chart_values_the_layer_and_the_guard() {
    let doc = read_norm("docs/INSTALL.md");
    assert_mentions(
        "docs/INSTALL.md",
        &doc,
        &[
            "`broker.publicHttpsEgress: true`",
            "`coordinator.extraEnv`",
            "`broker.extraEgress`",
            "`broker-egress-extra`",
            "makes the render fail",
            "can only add rules, never subtract from it",
            "a custom cluster domain and the bare `<service>.<namespace>` form are not checked",
            "--from-file=password=",
            "Build and push the three images",
            "x86_64 (amd64)",
            "The chart installs no channel adapter",
            "A live turn through the chart is not tested",
            "the layer sets `namespace: tenant-a` itself",
            "kubectl apply -k deploy/overlays/tenant-a-layer",
            "`KUBECLAW_ALLOW_FOREIGN_GATEWAY_HOST`",
            "Each install's DNS ClusterRoles read every pod, Service, endpoint and namespace",
            "cannot write in another",
            "pods labelled `kubeclaw.io/postgres-client`",
            "`kubeclaw.io/metrics-scraper`",
            "`%` or `\\`",
            "Dead keys do not fail over",
            "An entry with no `credential_ref` is a true passthrough:",
            "\"key\": \"vllm-api-key\"",
            "Where the variables go",
            "the chart value `coordinator.extraEnv: [{ name: KUBECLAW_AGENT_RUN_API, value: \"true\" }]`",
        ],
    );
    assert!(
        doc.contains("Where the variables and the egress go")
            && doc.contains("KUBECLAW_STT_UPSTREAM, value: openai-audio"),
        "the voice section shows the overlay patch and the chart values"
    );
}

#[test]
fn chart_texts_show_the_new_values_and_one_release_per_namespace() {
    let readme = read_norm("charts/kubeclaw/README.md");
    let notes = read_norm("charts/kubeclaw/templates/NOTES.txt");
    for (name, doc) in [("README", &readme), ("NOTES", &notes)] {
        assert_mentions(
            name,
            doc,
            &[
                "publicHttpsEgress: true",
                "extraEnv: []",
                "broker-egress-extra",
            ],
        );
    }
    assert_mentions(
        "NOTES",
        &notes,
        &["One release per namespace", "{{ .Release.Namespace }}"],
    );
    assert!(!notes.contains("only one release fits a cluster"));
    assert_mentions(
        "README",
        &readme,
        &[
            "--from-file=password=",
            "no channel adapter",
            "x86_64 (amd64)",
        ],
    );
    assert!(!readme.contains("--from-literal=password"));
}

#[test]
fn scenario_gaps_rows_say_what_was_and_was_not_run() {
    let doc = read_norm("docs/scenario-gaps.md");
    assert_mentions(
        "docs/scenario-gaps.md",
        &doc,
        &[
            "no released channel adapter",
            "A live model turn through the chart is untested",
            "checked the Helm path only",
            "render-tested, not run on a cluster",
            "(risk 476)",
        ],
    );
    assert_scenario_status("Multi-tenancy", "present");
    assert_scenario_status("Single-user self-host first run", "partial");
}

#[test]
fn risk_477_and_the_llm_routing_limits_are_documented() {
    assert_risk_exists(477);
    assert!(highest_risk(&read_raw("docs/PROJECT-STATE.md")) >= 477);
    let state = read_norm("docs/PROJECT-STATE.md");
    assert_mentions(
        "docs/PROJECT-STATE.md",
        &state,
        &[
            "477. **A hop silently changes what the model can see.**",
            "`[document omitted]`",
            "`[image omitted]`",
            "Startup logs a WARN per fallback target",
            // 461: the 300 s, the head timeout and the cooldown
            "the 300 s total request timeout",
            "`KUBECLAW_LLM_HEAD_TIMEOUT_SECS` (default 60 s",
            "`KUBECLAW_MODEL_FALLBACK_COOLDOWN_SECS` (default 30 s, 0 = off)",
            "never skips the last target of a chain nor a model without a chain",
            // 460: in-stream errors and empty streams
            "An error the provider reports INSIDE a 200 stream",
            "A stream that ends with no event at all is a `transport` failure",
            // 458 and 454
            "serialised to its text",
            "rewrites a history id outside `[a-zA-Z0-9_-]`",
        ],
    );
}

#[test]
fn install_documents_the_head_timeout_the_cooldown_and_the_hop_mapping() {
    let doc = read_norm("docs/INSTALL.md");
    assert_mentions(
        "docs/INSTALL.md",
        &doc,
        &[
            "| `KUBECLAW_LLM_HEAD_TIMEOUT_SECS` | `60` |",
            "| `KUBECLAW_MODEL_FALLBACK_COOLDOWN_SECS` | `30` |",
            "total request timeout of 300 s",
            "the last target of a chain keeps the 300 s",
            "only one call in each cooldown period pays the primary's wait",
            "never skips the last target of a chain nor a model without a chain",
            "An error the provider sends INSIDE a 200 stream",
            "Documents and images are mapped for the target's provider",
            "(risk 477)",
            "(accepted risks 453 to 461 and 477)",
        ],
    );
}
