//! Docs gate for multiple LLM providers with routing (scenario 7a, `docs/specs/2026-12-02-v2-multi-llm.md`): the INSTALL section and
//! its grammar, the two variables in the reference, the scenario row, risks 453-458, the changelog entry, the M2a erratum and the e2e
//! overlay. No cluster: string presence in the shipped docs, whitespace-normalised.
mod support_docs;
use support_docs::{
    assert_changelog_mentions, assert_heading, assert_mentions, assert_risk_exists,
    assert_scenario_status, read_norm, read_raw,
};

#[test]
fn install_has_the_multiple_providers_section_after_choose_the_model() {
    let raw = read_raw("docs/INSTALL.md");
    assert_heading(
        "docs/INSTALL.md",
        &raw,
        "### Multiple providers, routing and fallback",
    );
    let model = raw.find("### Choose the model (`KUBECLAW_MODEL`)").unwrap();
    let at = raw
        .find("### Multiple providers, routing and fallback")
        .unwrap();
    let next = raw
        .find("### Several hosts for one `local` channel (#149)")
        .unwrap();
    assert!(model < at && at < next, "the section is out of place");
}

#[test]
fn install_states_the_grammar_the_catalog_semantics_and_the_limits() {
    let doc = read_norm("docs/INSTALL.md");
    assert_mentions(
        "docs/INSTALL.md",
        &doc,
        &[
            "The bare string `\"header\"` stamps `Authorization: Bearer <secret>`",
            "stamps the raw secret, without a `Bearer ` prefix, into header N",
            "\"position\": { \"type\": \"header\", \"name\": \"api-key\" }",
            "/openai/deployments/<d>/chat/completions?api-version=<v>",
            "A new upstream needs its own egress clause.",
            "`;`-separated entries `name=kind:catalog_entry[:token...]`",
            "`noimages` (images are refused for this provider)",
            "`max_completion_tokens` (`openai_chat` only",
            "`;`-separated `model=provider`",
            "a model with no route goes to the provider named `anthropic`",
            "Fallback between providers and served-model accounting arrive in the next cycle",
            "**Thinking is dropped.**",
            "`kubeclaw/list_schedules` is sent as `kubeclaw_list_schedules`",
            "**Documents are degraded.**",
            "**Vision is per provider, not per model.**",
            "Give every routed model a price in `KUBECLAW_MODEL_PRICES`",
            "An agent profile's `model` may name a routed model",
            "accepted risks 453 to 458",
        ],
    );
}

#[test]
fn both_variables_have_reference_rows() {
    let doc = read_norm("docs/INSTALL.md");
    assert_mentions(
        "docs/INSTALL.md",
        &doc,
        &[
            "| `KUBECLAW_LLM_PROVIDERS` | empty |",
            "| `KUBECLAW_MODEL_ROUTES` | empty |",
        ],
    );
}

#[test]
fn the_scenario_row_is_partial_and_the_project_state_has_risks_453_to_458() {
    assert_scenario_status(
        "Multiple LLM providers with routing and fallback",
        "partial",
    );
    for n in 453..=458 {
        assert_risk_exists(n);
    }
    let doc = read_norm("docs/PROJECT-STATE.md");
    assert_mentions(
        "docs/PROJECT-STATE.md",
        &doc,
        &[
            "**Image and document support is per provider, not per model.**",
            "**Some Chat Completions dialects are unsupported.**",
            "**Thinking does not cross providers.**",
            "**Routing is by exact model id, per deployment and per profile only.**",
            "**The gateway still has one upstream per operation (cross-reference 156).**",
            "**Chat Completions servers differ in small ways.**",
            "**Multiple LLM providers: provider and routing (scenario 7a)**",
            "highest accepted risk 458 (next is 459",
            "the next item is scenario 7b",
        ],
    );
}

#[test]
fn the_changelog_and_the_m2a_erratum_record_it() {
    assert_changelog_mentions(&[
        "Multiple LLM providers: provider and routing",
        "`KUBECLAW_LLM_PROVIDERS`",
        "`KUBECLAW_MODEL_ROUTES`",
        "`openai_chat`",
        "`AnthropicProvider` is unchanged",
        "`unpriced_models`",
    ]);
    let m2a = read_norm("docs/specs/2026-09-12-v2-m2a-coordinator-runtime.md");
    assert_mentions(
        "m2a spec",
        &m2a,
        &[
            "**Erratum (multi-LLM 7a).**",
            "since multi-LLM 7a there is a second",
        ],
    );
}

#[test]
fn the_e2e_overlay_sets_both_variables() {
    let k = read_raw("e2e/manifests/kustomization.yaml");
    assert!(
        k.contains("name: KUBECLAW_LLM_PROVIDERS")
            && k.contains("value: \"openai=openai_chat:chat\"")
    );
    assert!(
        k.contains("name: KUBECLAW_MODEL_ROUTES") && k.contains("value: \"fake-openai=openai\"")
    );
}
