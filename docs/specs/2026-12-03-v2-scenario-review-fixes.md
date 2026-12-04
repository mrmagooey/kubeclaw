# Scenario-review fixes (SR1-SR7)

Status: decided 2026-12-03; implemented cycle by cycle on branches merged into programme/arch-review.


User request (verbatim, 2026-12-03): "Task fable subagents to review the scenarios that were delivered and fix any issues identified"

Standing constraints: no merge to main, no push, no tags/publishing; cycles branch off and merge --no-ff into local `programme/arch-review`. Leaves run Sonnet. Host build rules (CARGO_BUILD_JOBS=6, one build at a time, rustfmt only new/clean files, fn-length ratchet never raised).

Reviews: S1S5.md S2.md S3.md S4.md S6.md S7.md S8.md S10.md in the session scratchpad (not committed); each finding id below is <scenario>-<n> from those reports (8 Fable reviewers, read-only, HEAD 5b09aef5). One high finding (S1-1), ~17 medium, the rest low.

## Policy decisions

| # | question | options | chosen | why | confidence |
|---|---|---|---|---|---|
| P1 | Which findings to act on | (a) high+medium only (b) all, code-fix where cheap, docs/risk row otherwise (c) all as code | (b) | "fix any issues identified": every finding gets a disposition; lows that need large designs become recorded risks rather than half-built features (YAGNI) | high |
| P2 | Shape of the work | one big branch / one cycle per scenario / cycles grouped by code area | 7 cycles grouped by code area (below), sequential | disjoint file sets, reviewable diffs, sequential merges avoid risk-number and doc conflicts | high |
| P3 | Test tier per cycle | full gate each cycle / CI + affected e2e per cycle, one full 4-shard gate at the end before reporting | CI (all 7 jobs) + `e2e/gate-shards.sh affected` per cycle, full gate after the last cycle | each full gate is ~25-40 min; skill allows batching; full gate before the user-facing report | medium |
| P4 | Risk numbering | per-cycle reserved ranges / next free number at merge time | next free at merge time (476 upward); each cycle that adds risks moves the pins in docs_governance.rs, docs_runtime_safety.rs and the install_render.rs "unexpected risk N" guard (and its pin list) | sequential cycles make this conflict-free | high |
| P5 | Helm chart cannot carry coordinator env vars or extra broker egress (S1-1 high, S7-7, S10-6, S6-7) | per-feature values / generic `coordinator.extraEnv` + `broker.extraEgress` | generic: `coordinator.extraEnv` (list of name/value) and `broker.extraEgress` (list of NetworkPolicy egress rules rendered as an ADDITIVE policy `broker-egress-extra`) plus convenience `broker.publicHttpsEgress: true` (443 to 0.0.0.0/0 except network.* private CIDRs), default true in the minimal example | one mechanism fixes four findings; additive policy survives `helm upgrade` | high |

## Cycle SR1 — chart, deploy and install docs (S1, S8, cross-cutting)
- S1-1: P5. Minimal values example (INSTALL "Install with Helm", chart README, NOTES.txt) shows it; chart_test.sh render assertion that the minimal values admit broker 443 egress.
- S1-2: record "no released channel adapter" in scenario-gaps S1 unmet list and the Helm section (not extending the release set: new image + chart value is new scope).
- S1-3: render assertion (above); live chart turn recorded as a gap in risk text (needs an in-cluster LLM fake reachable through broker egress that excludes private ranges).
- S1-4 / S8-5: NOTES.txt "one release per namespace"; risk 451 title; INSTALL Postgres sentence; step 5 applies the layer dir.
- S1-5: generator emits `| quote` for namespace values; test with numeric namespace.
- S1-6: `seed --if-missing` checks the existing user holds the admin role, else non-zero exit with a clear message; store test.
- S1-7: password Secret via `--from-file` (or stdin), "three images", image architecture stated (x86_64/amd64).
- S8-1: thin layer sets `namespace: <tenant>`; exact apply command; install_render test asserts every namespaced object in the layer render carries the tenant namespace (verify by render).
- S8-2: new risk row + "What is shared" line: each install's DNS ClusterRoles read all pods/services cluster-wide; recommend single-namespace for mutually untrusted tenants; soften "cannot act in another". No chart single-namespace switch (recorded).
- S8-3: NOTES/README catalog examples use `{{ .Release.Namespace }}` / tenant placeholders; coordinator startup WARN when a gateway/first-party catalog host names `*.<ns>.svc` with ns != KUBECLAW_NAMESPACE (unit test).
- S8-4: reword scenario-gaps S8 row (what the live e2e covers vs render-only); risk text.
- S8-6: extend risk 462 to metrics-scraper label and fixed TokenReview audience `kubeclaw` (configurable audience: not now, recorded).
- S7-1: INSTALL keyless self-hosted example becomes token-gated (dummy `credential_ref`), with the passthrough warning; doc pin.
- S7-7, S10-6, S6-7: INSTALL S7/voice/agent-run "enable" steps show the overlay patch and the chart `coordinator.extraEnv` / `broker.extraEgress` values.
- S7-8 docs: path rules (`%`, `\`, dot segments), 401/403/credit-balance do not fail over; model-id charset: make `parse_routes` refuse `,` like `valid_model_id` (code, unit test).

## Cycle SR2 — release and SDK (S5)
- S5-1: `release.sh --publish` preflight refuses a `- unreleased` heading and the "Not tagged yet" paragraph; doc tests (docs_ecosystem.rs) accept either `- unreleased` or a dated heading `## [0.1.0] - YYYY-MM-DD` and the partial/present row accordingly; a short RELEASING checklist (docs/RELEASING.md) referenced from release.sh listing every file/test that changes at tag time.
- S5-2: check-packaging.sh adds a git-dependency consumer (`git = "file://$ROOT"`) on proto + both SDKs and runs `cargo check`; verify-consumer.sh covers all three.
- S5-3: correct the `coordinator_endpoint` comment; row says "two of seven adapters" (moving four adapters: not now).
- S5-4: per-session cancellation for the outbox stream (select on a session token) + test queuing a frame between sessions.
- S5-5: document image architecture (amd64) in CHANGELOG/INSTALL.

## Cycle SR3 — LLM routing and decoders (S7)
- S7-2: response-head timeout (default 60 s, env `KUBECLAW_LLM_HEAD_TIMEOUT_SECS`) applied only when the model has a fallback chain; per-primary cooldown in RoutingProvider: after an eligible failure, skip that primary for 30 s (env `KUBECLAW_MODEL_FALLBACK_COOLDOWN_SECS`, 0 = off); counted in kubeclaw_llm_fallbacks_total with a reason label? NO new label (keep metric shape); INSTALL + risk 461 text.
- S7-3: both decoders turn an in-stream `error` event/chunk into a typed LlmRequestError (overloaded/api_error/5xx class eligible); a stream that ends with zero events -> typed Transport error in RoutingProvider::attempt; MeteredStream records error; narrow risk 460.
- S7-4: startup WARN when a fallback target lacks a capability (images, documents) its primary has; Anthropic mapper honours `images == false` (replace with `[image omitted]`); risk row; INSTALL sentence.
- S7-5: non-string arguments serialised; differing non-empty id at an existing index starts a new call; tests.
- S7-6: Anthropic request mapper sanitises tool-use ids outside `[a-zA-Z0-9_-]` with a per-request reversible map; test.
- S7-9: test for reply-summary served-model recording; mid-loop hop with signed thinking then back to primary.

## Cycle SR4 — gateway metering and usage docs (S2)
- S2-1: for a streamed `/v1/chat/completions` request the gateway sets `stream_options.include_usage = true` in the forwarded body (merge, keep other options); test that a streamed chat call without the option yields a ledger row and trips a budget. Disconnect before final usage event: record in risk 407 text (no post-disconnect draining).
- S2-2: reword capability-author-guide:262 and risk 165.
- S2-3: S2 scenario row cites risk 469; "Invisible spend" points at voice chapter.
- S2-4: sandbox create/update emits `llm_credential_warnings("sandbox", ...)` if sandbox credentials reach the broker the same way (verify first; else risk 441 text).
- S2-5: gateway chat reads `prompt_tokens_details.cached_tokens` into cache_read; test.
- S2-6: budget set/remove writes an authz_audit row (like quota changes if those audit; else INSTALL says logged-not-audited — implementer checks quota precedent and matches it).
- S2-7: record "no per-member default budget" in risk 409 text.

## Cycle SR5 — turn resume (S3) + S4-3
- S3-1: turn-mode delegation claims carry an execution epoch (`resume_count`); LiveTurns stores the epoch; gateway refuses a mismatched epoch (TurnEnded); nested/agent counters reset per resume documented as a risk; test minting before takeover refused after resume; correct spec R14 via errata (spec text), risk row.
- S3-2: startup claim retried up to 3 times with backoff before releasing startup_done; fact-read error leaves the row for the next pass (not Failed); fix the log text; test with injected claim failure.
- S3-3: panic arm of spawn_resume_run sends the generic error End and settles scheduled pending; test if a panic hook exists, else unit.
- S3-4: settle_row ends a running row with end_routed_at set (or a channel_outbound row) as completed, send=false; test.
- S3-5: document plainly (INSTALL + scenario-gaps): inbound turns cut during hooks/transcription are not resumed. No re-run-from-payload (would repeat STT spend; recorded).
- S3-6: during drain, refusals end `failed` as outside the drain; only non-refusal failures leave the row running; test.
- S3-7: test resume after a route/model change with fake providers.
- S4-3: `has_open_work` counts unfinished `turn` rows.

## Cycle SR6 — voice (S10)
- S10-1: upload filename extension chosen from container magic first (ftyp->m4a, OggS->ogg, RIFF....WAVE->wav, ID3 or 0xFFEx/0xFFFx sync->mp3, fLaC->flac, 1A45DFA3->webm), then from the MIME map (only extensions on the OpenAI list); never `.aac`/`.audio`. An item matching neither is not sent upstream (no spend) and the injected line reads `[Voice note k/N (mime)]: [unsupported audio format]`. Unit tests per container; risk 472 sentence.
- S10-2: history rendering puts the stored `kubeclaw/stt` retained transcript inline next to its attachment block as a text part `[Voice note k/N transcript]: ...` when loading earlier user rows (it is the user's own utterance); compaction sees it; test two-turn without read_attachment grant.
- S10-3: `KUBECLAW_STT_TIMEOUT_SECS` (default 180) overall; transcripts already obtained are kept in the per-sha memo across a turn retry? memo is per process — record; speak wrapped in a 90 s total timeout; tests.
- S10-4: unit test parsing multipart_body with `multer` (dev-dep) — if adding a dev-dep is heavy, a hand parser in the test is NOT acceptable; use multer; fake-llm rejects missing `model` or filename extension outside the OpenAI list.
- S10-5: risk row: transcript bypasses on_turn_pre text and carries no speaker; INSTALL: llm_turn quota is the only STT rate limit.
- S10-7: truncation marker; speak result lost on resume -> risk row.
- S10-8: scenario-gaps row "present (fake upstream only; real-provider check outstanding)".

## Cycle SR7 — governance and agent-run API (S4, S6)
- S4-1: live schedule (not cancelled, not failed) counts as open work in has_open_work + preview; INSTALL sentence + risk 421; test.
- S4-2: durable self-erase resume at startup: users with a `self-erase confirmed` marker, disabled, not erased -> rerun erase_principal(SelfErase) (idempotent); test; docs corrected to match.
- S4-4: extend "Erasing a person" list + accounting effect sentence.
- S4-5: erase overwrites approval_request.conversation_ref with the placeholder for non-pending rows; test.
- S6-1: per-principal in-process async mutex taken before the process gate (a same-user waiter never holds a gate permit); gate timeout -> 503 `start_busy` with Retry-After; same-user lock timeout stays 409 `request_in_progress` with text not mentioning a key when none was sent; docs; test that user A's queued starts do not delay user B with 2 permits.
- S6-2: reference manifest deploy/reference/agent-run-api-proxy/ (nginx, path allow-list `/v1/agent-runs`, `/v1/approvals`, label admin-client, Service, NetworkPolicy) + render test that it forwards only those prefixes; INSTALL "Getting a credential for an outside client" (operator mints regular key in-cluster; approvals key requires a one-time in-cluster session; OIDC bearer status verified by implementer).
- S6-3: agent-run retention deletes the orphaned `run:<id>` conversation of an api-started run; test.
- S6-4: queue_notice skips kubeclaw-api; test.
- S6-5: affected.map adds agent_run_api to turn/*, task/*, policy, admin/access rows.
- S6-6: keep get/cancel/delete available while disabled, gate only start (404 on start); docs; test.

## Tightenings after coherence review (round 1: coherent with caveats)
- T1 (S3-1): the epoch bumps on EVERY re-execution under the same turn id (resume, scheduled pre_input re-run, young-queued re-run), not only on resume; use a dedicated monotonically increasing counter if resume_count does not cover all three.
- T2 (S6-1): the per-principal mutex wait is bounded by the existing 10 s start-lock budget (same 409 request_in_progress); map entries are removed when the last holder/waiter drops (Arc strong-count check or weak map).
- T3 (S2-1): when the gateway injects include_usage (caller did not ask), it strips the trailing usage-only chunk (`choices: []` with `usage`) from the client stream; if the caller asked, pass through. Upstream rejecting stream_options: recorded in risk 407 (operators of such upstreams see a 400; documented). Disconnect before the final usage event: accepted residual, stated in risk 407.
- T4 (S7-2): the cooldown never skips the last remaining target of a chain nor a model with no chain; a cooldown skip counts as a hop in kubeclaw_llm_fallbacks_total (no new label). S7-9 hop test covers a cooled primary mid-loop.
- T5 (S10-1): mp3 frame-sync detection requires the MPEG layer bits != 00, so raw ADTS AAC (layer 00) is not labelled mp3; raw ADTS with no other mapping is treated as an unsupported format (not sent; `[unsupported audio format]`), documented in risk 472.
- T6: SR7 re-reads and corrects the SR1 INSTALL agent-run enable text after S6-6 changes flag semantics.
- T7 (S8-3): coordinator REFUSES to start when a first-party gateway catalog host names `<svc>.<ns>.svc[.cluster.local]` with ns != KUBECLAW_NAMESPACE, unless `KUBECLAW_ALLOW_FOREIGN_GATEWAY_HOST=true`.
- T8 (P5): publicHttpsEgress keeps the private-CIDR exclusion with a render test asserting the except list.
