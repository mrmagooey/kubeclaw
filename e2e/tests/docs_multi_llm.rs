//! Docs gate for multiple LLM providers with routing and fallback (scenarios 7a and 7b, `docs/specs/2026-12-02-v2-multi-llm.md`): the INSTALL section and
//! its grammar, the two variables in the reference, the scenario row, risks 453-461, the changelog entry, the M2a erratum and the e2e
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
            "**4. `KUBECLAW_MODEL_FALLBACKS`: the fallbacks.**",
            "`;`-separated `model=fallback1,fallback2`",
            "A chain has 1 to 3 targets",
            "Chains are not followed transitively",
            "**Never mid-stream.**",
            "**Thinking is stripped on a hop.**",
            "The usage ledger, `kubeclaw_llm_calls_total{model}`, the price and the budget spend all use the served model",
            "The activity stream's `model_call` keeps the requested model",
            "Startup logs a WARN for a target",
            "up to 4 attempts per hop over up to 4 models",
            "**Routing is exact.**",
            "**A fallback target may have a smaller context window.**",
            "**Mid-stream failures are not covered by fallback.**",
            "**Fallback multiplies worst-case latency and cost.**",
            "**Thinking is dropped.**",
            "`kubeclaw/list_schedules` is sent as `kubeclaw_list_schedules`",
            "**Documents are degraded.**",
            "**Vision is per provider, not per model.**",
            "Give every routed model and every fallback model a price in `KUBECLAW_MODEL_PRICES`",
            "An agent profile's `model` may name a routed model",
            "accepted risks 453 to 461",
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
            "| `KUBECLAW_MODEL_FALLBACKS` | empty |",
            "| `kubeclaw_llm_requests_total{outcome,provider}` | counter |",
            "| `kubeclaw_llm_request_seconds{provider}` | histogram |",
            "| `kubeclaw_llm_fallbacks_total{from_model,to_model,reason}` | counter |",
        ],
    );
}

#[test]
fn the_scenario_row_is_present_and_the_project_state_has_risks_453_to_461() {
    assert_scenario_status(
        "Multiple LLM providers with routing and fallback",
        "present",
    );
    for n in 453..=461 {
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
            "**A fallback target may have a smaller context window.**",
            "**Mid-stream failures are not covered by fallback.**",
            "**Fallback multiplies worst-case latency and cost.**",
            "**Multiple LLM providers: fallback, served-model accounting and metrics (scenario 7b)**",
            "highest accepted risk 461 (next is 462)",
            "the next item is scenario 8 (multi-tenancy)",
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
        "Multiple LLM providers: fallback, served-model accounting and metrics",
        "`KUBECLAW_MODEL_FALLBACKS`",
        "`kubeclaw_llm_fallbacks_total",
        "`provider` label",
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
            && k.contains(
                "value: \"anthropic=anthropic:anthropic:/anthropic/v1/messages;openai=openai_chat:chat\""
            )
    );
    assert!(
        k.contains("name: KUBECLAW_MODEL_ROUTES") && k.contains("value: \"fake-openai=openai\"")
    );
}

#[test]
fn the_gateway_messages_route_follows_the_anthropic_provider() {
    let install = read_norm("docs/INSTALL.md");
    assert_mentions(
        "docs/INSTALL.md",
        &install,
        &[
            "A server that serves the Messages API under a path prefix is supported: declare the full path in `KUBECLAW_LLM_PROVIDERS`, for example `anthropic=anthropic:anthropic:/anthropic/v1/messages`; the coordinator's own calls and the workload gateway's `/v1/messages` both use that entry and path.",
            "`/v1/messages` posts to the catalog entry and path of the provider named `anthropic` (when its kind is `anthropic`; otherwise entry `anthropic`, path `/v1/messages`).",
            "`/v1/messages` has no variable of its own: it uses the catalog entry and path of the provider named `anthropic` in `KUBECLAW_LLM_PROVIDERS` (default entry `anthropic`, path `/v1/messages`).",
            "The provider named `anthropic`, when its kind is `anthropic`, also sets the entry and path of the workload gateway's `/v1/messages`.",
        ],
    );
    let state = read_norm("docs/PROJECT-STATE.md");
    assert_mentions(
        "docs/PROJECT-STATE.md",
        &state,
        &[
            "`/v1/messages` uses the catalog entry and path of the provider named `anthropic` (kind `anthropic`), so a prefixed Anthropic-compatible server works for both; it is still one upstream with no routing or fallback.",
            "| **Gateway messages path** |",
        ],
    );
    assert_changelog_mentions(&[
        "`POST /v1/messages` now posts to the catalog entry and path of the provider named `anthropic`",
    ]);
}
