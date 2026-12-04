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

/// SR4 (S2): gateway chat metering, the reworded risks 165/407/409/441, the budget docs and the audio pointer.
#[test]
fn gateway_chat_metering_and_the_usage_docs_say_what_the_code_does() {
    let state = read_norm("docs/PROJECT-STATE.md");
    assert_mentions(
        "docs/PROJECT-STATE.md",
        &state,
        &[
            "the gateway sets `stream_options.include_usage = true` in the forwarded body itself",
            "the trailing usage-only chunk removed from the stream it receives",
            "an upstream that rejects `stream_options` answers that call 400",
            "A client that disconnects before the final usage event is still under-recorded",
            "there is no per-member default budget",
            "Registration of a tool, capability or sandbox",
        ],
    );
    assert!(
        !state.contains("Usage never meters anything"),
        "risk 165 no longer says usage meters nothing"
    );
    let guide = read_norm("docs/capability-author-guide.md");
    assert_mentions(
        "docs/capability-author-guide.md",
        &guide,
        &[
            "a streamed call is metered whether or not you ask",
            "the gateway removes it from your stream",
        ],
    );
    assert!(!guide.contains("nothing is metered from it"));
    let install = read_norm("docs/INSTALL.md");
    assert_mentions(
        "docs/INSTALL.md",
        &install,
        &[
            "see the \"Voice and audio\" chapter (risk 469)",
            "Budget changes are logged by the coordinator",
            "not written to the audit log, the same as quota changes",
            "**No per-member default.**",
            "Registering such a tool, capability or sandbox returns",
        ],
    );
    assert_mentions(
        "docs/scenario-gaps.md",
        &read_norm("docs/scenario-gaps.md"),
        &["(risk 469, INSTALL \"Voice and audio\")"],
    );
}

#[test]
fn risk_165_says_every_line_ending_frames_events() {
    assert_mentions(
        "docs/PROJECT-STATE.md",
        &read_norm("docs/PROJECT-STATE.md"),
        &[
            "so CRLF streams are metered",
            "(and is then relayed unstripped)",
        ],
    );
}

/// SR5 (S3, S4-3): the turn-resume fixes. Risk 478, the corrected R14, the INSTALL and scenario-gaps sentences about the unresumed pre-input window,
/// the retry of the startup claim and the epoch of a turn's tokens.
#[test]
fn turn_resume_epoch_retry_and_pre_input_window_are_documented() {
    assert_risk_exists(478);
    assert!(highest_risk(&read_raw("docs/PROJECT-STATE.md")) >= 478);
    assert_mentions(
        "docs/PROJECT-STATE.md",
        &read_norm("docs/PROJECT-STATE.md"),
        &[
            "478. **A re-executed turn starts with fresh gateway budgets, and the workloads of the cut attempt lose their calls.**",
            "bumps the row's execution epoch",
            "`KUBECLAW_TURN_MAX_RESUMES + 1` times those caps",
            "a refusal (quota, usage budget, disabled principal, guard deny) ends the row `failed` as outside the drain",
        ],
    );
    assert_mentions(
        "docs/INSTALL.md",
        &read_norm("docs/INSTALL.md"),
        &[
            "An inbound message cut while its hooks or its transcription run is NOT resumed, and the user must send it again.",
            "after the `on_attachment` hooks, the speech-to-text of voice notes and the `on_turn_pre` hooks have run",
            "a claim that fails (a database still warming up after a restart) is retried up to 3 times, after 1 s, 2 s and 4 s",
            "The tokens of the cut attempt stop working.",
            "(risk 478)",
            "no `coordinator_restarted` End follows the reply",
        ],
    );
    assert_mentions(
        "docs/scenario-gaps.md",
        &read_norm("docs/scenario-gaps.md"),
        &[
            "an inbound turn cut while its attachment hooks, speech-to-text or `on_turn_pre` run (before its user message is stored) is NOT resumed and the user must send the message again",
            "the delegation tokens of a cut attempt are refused after a resume",
            "(risk 478)",
        ],
    );
    assert_mentions(
        "docs/specs/2026-12-01-v2-turn-resume.md",
        &read_norm("docs/specs/2026-12-01-v2-turn-resume.md"),
        &["R14 corrected: an old token is NOT dead"],
    );
}

/// SR6 (S10): voice fixes. Risks 479 and 480, the reworded 472, and the INSTALL sentences for the upload name, the unsupported format,
/// the transcript in history, the timeout variable and the speak bound.
#[test]
fn voice_review_fixes_are_documented() {
    assert_risk_exists(479);
    assert_risk_exists(480);
    assert!(highest_risk(&read_raw("docs/PROJECT-STATE.md")) >= 480);
    assert_mentions(
        "docs/PROJECT-STATE.md",
        &read_norm("docs/PROJECT-STATE.md"),
        &[
            "479. **The fallback transcript bypasses `on_turn_pre` text screening and carries no speaker; STT has no grant gate.**",
            "the `llm_turn` quota is the only rate limit on STT spend",
            "480. **A `kubeclaw/speak` mp3 is lost when its turn resumes after a restart.**",
            "A raw ADTS AAC stream",
            "[unsupported audio format]",
            "never `.aac` or `.audio`",
        ],
    );
    assert_mentions(
        "docs/INSTALL.md",
        &read_norm("docs/INSTALL.md"),
        &[
            "| `KUBECLAW_STT_TIMEOUT_SECS` | `180` |",
            "`[Voice note k/N transcript]: <text>`",
            "`[transcript truncated]`",
            "`[Voice note k/N (<mime>)]: [unsupported audio format]`",
            "the `llm_turn` quota is the only rate limit on STT spend (risk 479)",
            "One synthesis, retries included, is cut after 90 seconds",
            "(risk 480)",
        ],
    );
}

/// SR7 (S4, S6): live schedules, the durable self-erase resume, the erase list, the start gate, the reference proxy, retention of API
/// conversations and the disabled-flag semantics are documented as the code behaves.
#[test]
fn governance_and_agent_run_api_fixes_are_documented() {
    let install = read_norm("docs/INSTALL.md");
    assert_mentions(
        "docs/INSTALL.md",
        &install,
        &[
            "a live schedule (not cancelled, not failed) that targets a conversation counts as open work",
            "A coordinator restart between the reply and the end of the erase is resumed automatically",
            "`self-erase confirmed` audit row",
            "**Accounting effect:**",
            "overwrites `conversation_ref` with the `erased:<uuid>` placeholder on the conversation's approval rows",
            "`deploy/reference/agent-run-api-proxy/`",
            "**Getting a credential for an outside client.**",
            "**An OIDC token is not accepted on `/v1/*` directly**",
            "`503 start_busy` with `Retry-After: 2`",
            "with it `false` only a START (`POST /v1/agent-runs`) answers `404 agent_run_api_disabled`",
            "Agent-run retention also deletes the `run:<id>` conversation of each pruned run that was started through the API",
            "**`/v1/approvals` is forwarded on purpose**",
            "`X-Forwarded-For`",
        ],
    );
    assert_mentions(
        "docs/ADMIN-API.md",
        &read_norm("docs/ADMIN-API.md"),
        &[
            "`start_busy`",
            "get, list, cancel and delete keep working for the caller's own runs",
            "(the message names no `Idempotency-Key`)",
        ],
    );
    assert_mentions(
        "docs/PROJECT-STATE.md",
        &read_norm("docs/PROJECT-STATE.md"),
        &[
            "425. **A failed self-erase leaves the account disabled and partly erased.**",
            "a live schedule (cancelled and failed ones do not count)",
            "`503 start_busy`",
            "`deploy/reference/agent-run-api-proxy/`",
        ],
    );
}
