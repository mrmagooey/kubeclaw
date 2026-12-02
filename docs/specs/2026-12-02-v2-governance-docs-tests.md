# v2 governance, docs and tests (remediation R2 after the goal review)

Status: approved r3 (auto-develop remediation R2 after the goal review; coherent at round 3). Closes the governance, documentation-accuracy
and missing-test gaps the Fable goal review found in the 2026-11-29 architectural-review programme (integration branch
`programme/arch-review`; R1, `docs/specs/2026-12-02-v2-runtime-safety.md`, is merged). Branch `fix/governance-docs-tests`. R3 will take
structure (god-function regrowth), SDK ports, release tooling and the Helm chart.
Builds on `docs/specs/2026-12-01-v2-data-governance.md` (cited as "DG"), `docs/specs/2026-11-21-v2-tool-call-rationale.md`,
`docs/specs/2026-12-02-v2-agent-run-api.md`, `docs/specs/2026-12-01-v2-usage-budgets.md`, `docs/specs/2026-11-29-v2-retention.md`,
`docs/specs/2026-11-29-v2-postgres-safety-net.md` and `docs/specs/2026-11-29-v2-ci-and-doc-tests.md`.

## Request and findings

User, verbatim: "Deliver all the architectural fixes using auto-develop, then fix all the docs, then sequentially fix the partial and absent
status scenarios", then, after scenario 6: "Once finished, task fable reviewers to re review the implementations vs their stated goals".
Constraints: no outward action; merge only into the local `programme/arch-review`; existing patterns; YAGNI. Findings (verified in the tree
on this branch; where the review's own wording was wrong the tree wins and the spec says so):

- **F-identity.** INSTALL `:2166` and DG E14 / 8.4 step 6 say the identity rows are deleted on erase. They are kept: the tombstone needs them
  to refuse re-provisioning (`crates/store/tests/principal_erase.rs:166` "retained by design"; `crates/coordinator/tests/admin_user_erase.rs`
  "identity rows are what keep the block"; ADMIN-API `:276`; INSTALL `:2150` already says so). The `/forget-me` prompt's "This keeps"
  (`crates/coordinator/src/self_erase.rs:27`, copied at INSTALL `:2164`) omits the link between the channel identity and the disabled account.
  The real refusal text is NOT `identity_invalid` on a native channel (section 1).
- **F-rationale.** `authz_audit.rationale` and `approval_request.rationale` (migration `0071`: the model's stated reason, free text up to 500
  characters, on by default through `KUBECLAW_TOOL_RATIONALE`) can paraphrase user content. Neither a principal erase nor a conversation erase
  touches it; INSTALL does not say so; risks 421-428 do not cover it. The disabled-principal deny path writes the rationale
  (`crates/policy/src/sql.rs:299-310`).
- **F-survivors.** Decided `approval_request` rows (30 days, fixed) and ended `turn` rows of the user in conversations the erase does not
  remove (`KUBECLAW_RETENTION_TURN_DAYS`, default 30; not fixed as the review assumed) survive an erase; nothing says so.
- **F-reach.** The agent-run API docs never say how an external client reaches the admin listener: 9002 admits only same-namespace pods
  labelled `kubeclaw.io/admin-client: "true"` (INSTALL `:1843`), and exposing 9002 also exposes `/authenticate` and `/admin/*`. No risk row.
  Also: INSTALL `:4563` "can overshoot the API cap by a few" is stale (the start lock, `agent_run::lock_api_start`, serializes one user's starts:
  `turn/agent/api.rs:240-262`); INSTALL `:4573` "One coordinator replica: starts in flight are not coordinated across replicas" contradicts risk 440
  and R1; ADMIN-API `:1248` "never burns the key" is too strong (`api.rs:513-522`, `lost_cap_refusal`: a start that lost the 20-task cap to a
  non-API start of the same user burns a sent key); the step-1 role in INSTALL `:4539-4548` uses e2e fixture names (`tool:http_get`,
  `credential:echo-passthrough`); there is no worked approval sequence; no test decides an API run's approval with an approvals-flagged key
  (`agent_run_api_routes.rs:1428` uses the session; `approvals_api.rs:246` uses a key on a chat turn).
- **F-stale.** Statements that no longer hold, with their locations in section 5.
- **F-doc-pins.** Doc-wording pins grew (`scripts/doc-test-needles.py`: 5116 -> 5534 needles; e2e `docs_*.rs` 57 -> 63 files incl. the helper
  self-test). The six phase-3 files pin risk titles, scenario-gaps status cells and CHANGELOG phrases against `docs/DOC-TESTS.md`'s own rules,
  so every status edit needs a test edit. `scripts/check-packaging.sh` is not a CI job. `docs_admin_api.rs` derives no keys for the
  `/v1/agent-runs` view or the usage/budget objects.
- **F-untested.** No test drives `KUBECLAW_RETENTION_*_DAYS` from the environment through the config and the spawned loop to deleted rows; no
  test restores over the live database and starts a coordinator on it; out of the box four retention settings keep forever (audit, task
  results, agent runs, conversations) with no signal; group (team) budgets have no e2e.

## Scope

In: the principal-erase and conversation-erase rationale scrub with counts; the identity-row and survivor documentation; the agent-run API
reach and correction docs, a risk row and the approvals-key test; every stale doc item; derived ADMIN-API keys; doc-pin helpers and
conversions; the `packaging` CI job; `CoordinatorConfig::from_lookup` and the retention wiring test; the opt-in live-restore e2e; the group
budget e2e; the startup keep-forever INFO line; status files.

Out: a rationale column on `authz_audit` linking policy rows to a conversation (new column; the limit is documented instead); deleting
audit rows; a separate listener for `/v1/*`; changing any retention default; a migration (none planned; review added `0097`, see the errata below); a needle-count
ratchet; deleting all prose pins; the live-restore test in the gate; multi-replica anything.

## Decision table (effective set; G ids replace the log's E ids)

| # | Question | Chosen | Why | Log |
|---|---|---|---|---|
| G1 | Identity rows on erase | Keep them; fix INSTALL `:2166`, DG errata, the `/forget-me` prompt; a native-path coordinator test pins the real refusal BEFORE the e2e is tightened | Deliberate and tested; only the claims are wrong; the log's `identity_invalid` is wrong on a native channel (section 1) | E1'' |
| G2 | Rationale after erase | Scrub (set `NULL`), do not delete: principal erase on every `authz_audit` and `approval_request` row of the user; conversation erase on the conversation's approval rows and run and approval-turn audit rows; the disabled-principal deny row stops writing one; `rationale_scrubbed` counts; the policy-path limit is documented and a risk | Free text can paraphrase user content; who/what/when is the audit's purpose | E2'' |
| G3 | 30-day survivors, audit retention | Document in INSTALL "What is retained" and tell operators to set `KUBECLAW_RETENTION_AUDIT_DAYS` while rationale is on | Accuracy | E3, E3' |
| G4 | Reaching the agent-run API | Docs plus a risk, no new listener: a new INSTALL paragraph "Reaching it" | YAGNI; the shared listener is a documented trade-off | E4 |
| G5 | Agent-run doc corrections | Exact cap, serialized starts, key-burn wording, example role, worked approval sequence, and an integration test deciding with an approvals-flagged key | Accuracy and the missing test | E5 |
| G6 | Stale docs | Fix each listed location; the adapter guide cites function names | Accuracy | E6 |
| G7 | ADMIN-API keys | Key sets derived from the production serializers, not from source text or a constant | Keeps the newest objects honest | E7' |
| G8 | Doc-pin cost | Structural helpers in `support_docs`; convert status, risk-title and CHANGELOG-phrase pins in six files; keep trust pins; a DOC-TESTS rule; no ratchet | Cuts the edit cost; legitimate pins stay free to grow | E8' |
| G9 | CI gap | `packaging` job in `scripts/ci.sh`, the workflow and the self-test | Closes a recorded hole | E9' |
| G10 | Retention wiring | `CoordinatorConfig::from_lookup` (OsString) with `from_env` delegating; own test binary, one test | Covers env -> config -> spawned loop -> deleted rows without mutating the process environment | E10'' |
| G11 | Restore over the live DB | Opt-in e2e (`#[ignore]` + `KUBECLAW_E2E_RESTORE_LIVE=1`), never in the gate; coordinator is the only DB client | Goal-critical path never exercised; it is destructive for the shard | E11'' |
| G12 | Group budget | e2e in `usage_budgets.rs`: two users in a group, the second refused after the first's spend | Missing team-level coverage | E12 |
| G13 | Keep-forever signal | One INFO line at startup listing retention classes at 0; no default change | Cheap visibility; upgrade safety | E13' |
| G14 | Status files | R2 status row, risks 445-448, current numbers, scenario-gaps rows, CHANGELOG entry; the structural helpers land BEFORE the new risks are pinned | Accuracy; approval amendment | E14 |
| G15 | Tests | Three levels (section 14) | Pattern | - |

## 1. Identity rows and the erase docs (G1)

**Facts.** `erase_principal_rows` (`crates/store/src/principal_erase.rs:78`) never touches `identity`; `native_identity_scrubbed` counts
`message.native_identity` labels, not identity rows. A later message from an erased user's channel identity therefore resolves
(`kubeclaw_store::resolve_principal`, `store/src/lib.rs:98`, no status filter) to the disabled tombstone, not to the anonymous principal.
What the wire shows depends on the scheme (verified in the tree):

- `none` and `adapter_attested` (and, by `may_claim`, `matrix_event` and `signed_webhook`, `channel/mod.rs:251-261`): no conversation claim is
  made, so `claim_or_load` does not refuse; the turn reaches `admit_input` (`turn/body.rs:519`), which refuses a non-active principal with
  `PrincipalDisabled`, whose text is deliberately the anonymous one (`turn/mod.rs:4166-4170`, `quota::ANONYMOUS_DENIED_MESSAGE`): End with code
  `turn_error` and text `not permitted: this identity has no access on this channel`. The existing e2e branch (`e2e/tests/self_erase.rs:196-205`)
  already accepts exactly this. The log's expectation (`identity_invalid`) holds only where a claim is made or the token is verified.
- `oidc_jwt`: `resolve_oidc_claims` (`channel/mod.rs:2699-2716`) and the claim arm (`channel/mod.rs:2565-2572`) answer code `identity_invalid`,
  text `identity could not be verified` (`IDENTITY_INVALID_CODE`/`_MESSAGE`, `channel/mod.rs:50-51`).

**Native-path test first (E1'').** New integration test in `crates/coordinator/tests/channel_service.rs`, next to
`an_inbound_message_from_an_unlinked_identity_falls_back_to_anonymous_not_silently_dropped` (`:866`), reusing its `insert_channel`,
`spawn_server`, `register_msg` helpers: `an_erased_users_channel_identity_is_refused_not_anonymous_not_provisioned`. It links an identity to a
user, disables the user and runs `principal_erase::erase_principal` (or sets `status = 'disabled'` and `erased_at`), sends an Inbound from that
identity on a `none` channel in a NEW conversation, and pins the exact End: `error.code`, `error.message`, no model text, the identity row still
present, no new `user` row. It pins what the code does; if the observed End differs from the expectation above, the observed one is what INSTALL
and the e2e state and the implementer tells the coordinator in the commit message. A second case drives a conversation of the erased user that
already exists (same End). Only after this test passes is `e2e/tests/self_erase.rs` tightened: the `matches!(code, identity_invalid | turn_error)`
and the conditional text check become one assertion of the pinned code and text; the stale comment (`:187-189` "the identity rows are deleted")
is rewritten.

**Docs.**
- INSTALL `:2166`: replace "the identity rows are deleted, so the sender is anonymous and has no access on the channel (`turn_error`, ...)" by:
  the identity rows are kept, so a later message resolves to the disabled account and is refused: `turn_error` with `not permitted: this identity
  has no access on this channel` on `none`, `adapter_attested`, `matrix_event` and `signed_webhook` channels (the text an unlinked sender also
  gets, though this identity IS linked), `identity_invalid` (`identity could not be verified`) on `oidc_jwt`. Only `:2166` changes: `:1182`
  and `:3340` describe genuinely unlinked senders and stay.
- INSTALL `:2164` blockquote and `REQUEST_PROMPT` (`self_erase.rs:24-29`): "This keeps: messages you sent in group or shared conversations,
  audit records, the link between your channel identity and the disabled account, and your username as a disabled account." The tests compare
  with the constant (`crates/coordinator/tests/self_erase.rs:397`), so the constant and the blockquote change together; `docs_data_governance.rs`
  gains the new sentence as an exact trust pin.
- DG: errata item **E17** (appended after E16): E14 and 8.4 step 6 (`:291`, `:544`) and the "known limit" sentence at `:488` said the identity
  rows are deleted; they are kept (see here and INSTALL); the disabled-principal deny row no longer carries a rationale (G2). The stale lines get
  "(corrected by E17)".
- `crates/store/tests/principal_erase.rs:166` and ADMIN-API `:276` already state the truth; unchanged.

## 2. Rationale scrub (G2)

Free text the model wrote about a tool call can quote the user. The audit facts are not personal data in the same way; they stay. No column is
added: scrubbing sets the existing nullable column to `NULL`.

**Principal erase** (admin and self: both run `principal_erase::erase_principal`, `coordinator/src/principal_erase.rs:125`, whose last step is
`erase_principal_rows`, so running turns and tasks are cancelled before it). In `erase_principal_rows`, inside its one transaction and before the
`erased_something` audit decision: `UPDATE approval_request SET rationale = NULL WHERE principal = $1 AND rationale IS NOT NULL` and
`UPDATE authz_audit SET rationale = NULL WHERE principal = $1 AND rationale IS NOT NULL` (index `authz_audit_principal_idx`,
`approval_request_principal_created_idx`). `PrincipalEraseCounts` gains `rationale_scrubbed: u64` (rows with a non-NULL rationale only, both
tables), included in `erased_something()` (a rationale-only scrub writes the audit row, a re-run yields zeros and none), in the audit reason
(`... rationale_scrubbed={}`), in the admin erase JSON (`admin/user_routes.rs:484-492`, key `rationale_scrubbed`, so the CLI summary prints it) and
in the tracing line. ADMIN-API `:288-293` documents the key (the example response and the field text).

**The disabled-principal deny row.** `crates/policy/src/sql.rs:299-310` passes `req.rationale.as_deref()` when the principal is disabled or gone.
It passes `None`: a straggler tool call after the erase can no longer add a rationale. Test in `crates/policy/tests/disable.rs`.

**Conversation erase** (admin, retention, the adapter delete, the API delete, and the principal erase's own conversations: all go through
`conversation::erase_core`, `store/src/conversation.rs:1749`). At the existing run lock (`:1997`, `SELECT id FROM agent_run WHERE conversation_id`)
the transaction already holds the conversation's `run_ids`; it additionally collects, BEFORE the conversation DELETE cascades the runs and
before `approval_request.agent_run_id` is set NULL (migration 0078), the `turn_id`s of the conversation's approval rows
(`SELECT turn_id FROM approval_request WHERE channel_instance = $1 AND conversation_ref = $2`, migration 0070; the erase does not rewrite
that ref). Then, in the same transaction and before the DELETE: `UPDATE approval_request SET rationale = NULL WHERE channel_instance = $1 AND
conversation_ref = $2 AND rationale IS NOT NULL` and `UPDATE authz_audit SET rationale = NULL WHERE rationale IS NOT NULL AND (agent_run_id =
ANY($run_ids) OR turn_id = ANY($turn_ids))`. No lookup through the `turn` table (its rows are deleted early in the same transaction,
`:1932`, and pruned after 30 days anyway). Lock order stays task -> agent_run -> approval_request. The audit statement is skipped when both id
lists are empty (the common case); review added migration `0097` with partial indexes `WHERE rationale IS NOT NULL` on `authz_audit (agent_run_id)`, `authz_audit (turn_id)` and
`approval_request (channel_instance, conversation_ref)`, and split the audit statement into one UPDATE per key, so a non-empty case uses an
index instead of scanning (risk 445). `EraseCounts` gains `rationale_scrubbed` (rows scrubbed across both statements); the
conversation-erase audit reason (`:2084`) gains `rationale_scrubbed={}`; the admin and retention tracing lines print it. A conversation erase
returns `Ok(None)` when the conversation is gone, so a re-run writes nothing. `EraseReport` (principal erase) does not aggregate the
conversations' counts: their numbers are in their own audit rows.

**Coverage, stated exactly (INSTALL and risk 445; the review's amendment: confirmed in the tree).** Only the `insert_approval_audit*` family
(`store/src/audit.rs:388-430`; callers `turn/mod.rs:914`, `gateway/mod.rs:1039`, `gateway/mcp.rs:699`, `approval_request.rs:130,391,543`) sets
`authz_audit.turn_id`; the policy path (`write_audit`, `AuditInsert`, no turn id) sets at most `agent_run_id`. So a conversation erase scrubs the
rationale of that conversation's subagent-run rows and approval rows (the approval-derived audit rows reachable by run id or approval turn id).
Ordinary chat-turn policy rows carry neither a run nor a turn id and keep their rationale until a principal erase or
`KUBECLAW_RETENTION_AUDIT_DAYS`. Approval-derived audit rows whose `approval_request` was already pruned (30 days) are no longer reachable by a
conversation erase. A row that can carry a rationale with a turn id but no approval row is not known to exist; the risk text says "reachable via
run id or approval turn id", not "all".

**Tests.** Store (`crates/store/tests/principal_erase.rs`, `crates/store/tests/conversation_erase.rs`):
principal erase scrubs both tables for the user and not for a bystander, counts only non-NULL rows, a re-run yields zeros and no new audit row;
a policy-path row (NULL turn id, NULL run id) is scrubbed by the principal erase and KEPT by a conversation erase (documented limit); a
conversation erase scrubs the approval rows of its ref, the audit rows of its run ids and of its approval turn ids, leaves another
conversation's rows and a bystander's; counts; the audit reason carries `rationale_scrubbed`. Coordinator (`admin_user_erase.rs`,
`self_erase.rs`, `admin_conversations.rs`): the JSON key, the self-erase path. Policy (`disable.rs`): the deny row has a NULL rationale.

## 3. The 30-day survivors and audit retention advice (G3)

INSTALL "What is retained, by design" (`:2144-2152`) gains: **decided `approval_request` rows** (now without rationale after an erase of their
principal or conversation) stay until the fixed 30-day prune; **ended `turn` rows of the user in conversations the erase does not remove**
(group and shared conversations) stay until `KUBECLAW_RETENTION_TURN_DAYS` (default 30; `0` keeps them). And, in "What is retained" and in the
`KUBECLAW_TOOL_RATIONALE` row (`:3056`): with `KUBECLAW_TOOL_RATIONALE` on, set `KUBECLAW_RETENTION_AUDIT_DAYS` (`7..=3650`) to bound how long a
rationale that no erase reached is kept; it is the only bound for the policy-path rows (section 2). The data-governance and conversation-retention
text that says a conversation erase removes derived data names the rationale scrub and its limit.

## 4. Agent-run API reach, corrections and the approvals-key test (G4, G5)

**INSTALL "The agent runs API"** (`:4530-4575`):
- New paragraph **Reaching it.** after **Enable it.** (`:4534`): the routes live on the admin listener (9002); in-cluster clients carry the label
  `kubeclaw.io/admin-client: "true"` (INSTALL `:1226`, `:1843`); a client outside the cluster is served by a reverse proxy or Ingress that
  forwards ONLY `/v1/agent-runs*` and `/v1/approvals*` and terminates listener TLS ("Network exposure and listener TLS", `:1226-1230`);
  never expose 9002 wholesale: it also serves `/authenticate` and `/admin/*`. Trust pin (exact, one sentence): the "never expose 9002 wholesale"
  sentence.
- `:4563` Caps: the cap is exact: starts of one user are serialized by a database lock (`agent_run::lock_api_start`, wait 10 s, else `409
  request_in_progress`), so the count and the insert cannot interleave; the 20-task and global caps can still be lost to a start from another
  source after the read (the burned-key case below). Delete "can overshoot ... by a few".
- `:4573` Limits: replace "One coordinator replica: starts in flight are not coordinated across replicas" by the R1 truth: one replica is
  enforced by the singleton lock; the per-user start lock is a database lock; the long-poll waiter caps are per process (risk 440).
- `:4539-4548`: say the role is an EXAMPLE (names of tools and credentials are the operator's), and replace the e2e fixture names `http_get` and
  `echo-passthrough` by placeholders `<tool>` and `<credential-id>` in a comment line.
- `:4569` Approvals gains the worked sequence: the start answers `202` with `approvals: true`; poll `GET /v1/agent-runs/:id` until `status` is
  `waiting` and `pending_approval_id` is set; `GET /v1/approvals/:id` returns the request and `arguments_sha256`; `POST
  /v1/approvals/:id/decision` with `{"decision":"approve","arguments_sha256":"<that value>"}` (`409 arguments_mismatch` otherwise) decides it, with
  a session or an API key created with `--approvals`; the run resumes and the next `GET` shows its progress. `kubeclaw-admin api-key create
  --username <u> --name <n> --approvals` makes the key.
- Idempotency (`:4567`) keeps its text and gains: a start refused for a cap before the run is created burns nothing; one that lost the running-task
  cap to a concurrent non-API start of the same user burns a sent key and the 429 text says so (`this Idempotency-Key is used up`).

**ADMIN-API** `:1248` (the end of the POST refusals paragraph): replace "so it never burns the key" by: a refusal before the run is created writes no task row and does not use
the key; the exception is a `429 capacity_reached` whose text says the key is used up (a concurrent start of another source took the last
running-task slot): after that, and after `409 idempotency_key_used`, retry with a new key. The ADMIN-API route docs for `/v1/approvals` already
exist; the worked sequence is cross-linked, not duplicated.

**Test (E5).** `crates/coordinator/tests/agent_run_api_routes.rs`, next to `a_run_parked_on_an_approval_shows_its_id_cancels_and_a_decision_finishes_a_twin`
(`:1428`): `a_waiting_runs_approval_is_decided_with_an_approvals_flagged_api_key`. It mints an ordinary key and an `approvals: true` key through
`POST /admin/users/ann/api-keys` (the pattern of `auth_matrix_session_keys_no_credential_and_a_disabled_api`, `:1677`), starts a run with
`approvals: true`, executes it to `waiting`, and asserts: the ordinary key's `GET`/`decision` on `/v1/approvals` is `403 approvals_key_required`
(the run stays `waiting`); the approvals key reads the request, a wrong `arguments_sha256` is `409`, the right one `200`, and after `execute` the
run advances (the twin test's second park or completion). This is the only test on the API-run plus approvals-key combination.

## 5. Stale docs, exact locations (G6)

Re-grep every line number before editing; those below are verified on this branch.

- INSTALL `:2816` "never pruned by age": conversations and blobs are kept by default but conversation retention exists
  (`KUBECLAW_RETENTION_CONVERSATION_DAYS`, default `0`); reword to "kept indefinitely unless a conversation retention age is set (see
  "Retention"); unreferenced blobs are swept after 1 hour". `:2817` keeps the three keep-forever settings and adds the conversation setting.
- PROJECT-STATE header `:8-11` ("Update 2026-11-30: ... phase 1 ... only"): add a dated line (2026-12-02) that phase 2, phase 3 scenarios 1-6
  and remediations R1 and R2 are merged to `programme/arch-review`, still not to `main`; `:23` ends "fixed or documented on
  `fix/forgejo-issues-2` (not yet merged to `v2`)": `v2` is deprecated, so it says "merged into `main`" only if that is true (check `git branch
  --contains`), else "history"; section 5 "What to do next" (`:2688`) gets a preface "Current" listing the open items (R3: structure, SDK ports,
  release tooling, the Helm chart; the `v0.1.0` tag and any merge to `main` are the user's acts) and marks 5a-5g as history ("Done" or
  "merged"), changing no other text.
- PROJECT-STATE `:132` (Postgres safety net) lists "**a post-restore sweep hold**" as still open ("the only switch today is starting the
  coordinator without the managed-volumes RBAC"): it is built (DG part D: `restore.sh` writes `kubeclaw_restore`, `volume orphans list|release`,
  risks 427-428), so it moves out of the open list. `:133` "the 56 e2e doc tests" becomes "the e2e doc tests (`e2e/tests/docs_*.rs`)" (no
  count; there are 62 plus the helper self-test) and the job list gains `packaging`; `:138` and `:139` "**not merged**" become "**not merged to
  `main`**" (they are merged to `programme/arch-review`); risk 81 (`:1261`): "5 MiB ceiling (64 MiB when the large tier is on) and the mime
  allow-list (images, audio and the document types; `blob.rs:24,137`)"; risk 429 (`:2504`): `VerifyError` is typed and shipped
  (`capability-sdk/src/verify.rs:22`), so the text keeps only the `anyhow::Result` of `KeyClient::fetch` (`fetch.rs:108`) and the
  `jsonwebtoken` 9 type, and drops "typed errors are a later (breaking) refinement" for verification.
- scenario-gaps `:30-33` heading and intro ("Status after phase 1 and phase 2", "on branch `docs/phase2`"): retitle "Status after phases 1 to 3
  (2026-12-02)" and say statuses are on `programme/arch-review`; `:63-64` ("Nothing here says phase 3 has begun or what it will deliver"):
  replace by a sentence that phase 3 scenarios are built and the rows below are their current status; `:69` metric names: `kubeclaw_usage_*` and
  `kubeclaw_budget_*` become `kubeclaw_llm_tokens_total`, `kubeclaw_llm_cost_microusd_total`, `kubeclaw_llm_calls_total`,
  `kubeclaw_llm_usage_unmeasured_total`, `kubeclaw_usage_write_failures_total`, `kubeclaw_budget_refusals_total`,
  `kubeclaw_budget_check_failures_total` (`crates/coordinator/src/usage.rs:15-48`). `:71` (data governance) and `:73` (external run-agent API)
  gain the R2 facts (rationale scrub scope, reaching the API from outside).
- `docs/channel-adapter-guide.md` hard-coded line references (`:164`, `:171-172`, `:177`, `:179`, `:180`, `:203-204`, `:213`; already wrong,
  e.g. `verify_signed_webhook` is at `signed_webhook.rs:445`, not `:466`): cite names instead: `ChannelManifest.features` (store `registry.rs`),
  `effective_features` and `approval_control_covered`/`cancel_covered` (`channel/mod.rs`), `output::echo_features`, `output::effective_output`,
  `output::effective_thinking`, `signed_webhook::VerificationConfig`, `verify_signed_webhook`, `registry_routes::validate_basestring_template`.
- `e2e/tests/retention.rs:2` "its six classes": the file lists six of the ten series the coordinator creates (nine store classes and
  `conversation`, `retention::CLASSES` plus `CONVERSATION_CLASS`); its `CLASSES` const (`:20-27`) gains `turn`, `usage`, `usage_daily` and
  `conversation`, and the header says ten.
- INSTALL `:3010` `KUBECLAW_RETENTION_TICK_SECS` ("**Test only.**") and `config.rs:233`, `:1095` ("test-only"): section 9.
- DOC-TESTS.md file list: the new `docs_governance.rs` entry and the rule of section 7.

## 6. Derived ADMIN-API keys (G7)

`docs_admin_api.rs` derives the approval object from `serde_json::to_value(&ApprovalView{..})` and the run, schedule and audit objects from
source text. Nothing covers `/v1/agent-runs` (`admin/agent_run_api.rs`: `base_view` `:285`, `list_item` `:316`, `run_view` `:321`,
`fresh_view` `:354`) or the usage objects (`admin/usage_routes.rs`: `BudgetResponse` `:157`, `ReportRowResponse` `:342`, `CallResponse`
`:470`). New tests in `crates/coordinator/tests/docs_admin_api.rs` build the objects through the production builders and compare their key sets
with the documented field tables:
- agent-run view: make `list_item` and `fresh_view` `pub` (doc comment: used by the docs test), build an `ApiRun` (check its fields are
  constructible from the test crate; otherwise move the test into `admin/agent_run_api.rs` as a `#[cfg(test)]` unit that reads the doc through
  `include_str!`, reusing no copy of a key list). Keys of `fresh_view(&run)` == the keys in ADMIN-API's `Object.` bullet (`:1238`, via `brace_set`);
  keys of `list_item` == those minus `task`, `result`, `result_source`, `pending_approval_id`, `approvals` (the documented omission in the GET list
  section); `run_view` is `fresh_view` plus the same keys, so one builder per shape suffices.
- usage: make the three response structs `pub` (their `From` takes store types: build with literal rows) and compare `serde_json::to_value` keys
  with the `GET /admin/usage/budgets` table (`brace_set`/`table_first_column`: `subject`, `metric`, `period`, `limit`, `spent`, `unpriced_calls`,
  `resets_at`), the `GET /admin/usage` row table (`key`, `tokens`, the four classes, `cost_usd`, `calls`, `unpriced_calls`) and the calls table.
- No hand-maintained key constant is added; where a key set cannot be built (a type with private fields) the test says why in a comment and
  falls back to the struct-source extraction already used for `AuditRowResponse`, never to a typed copy.

## 7. Doc-pin structural helpers and conversions (G8)

**Helpers** (`e2e/tests/support_docs/mod.rs`, pure string work like the rest, tested in `docs_support_selftest.rs`): `risk_exists(project_state_raw,
n) -> bool` (a line starting `n. ` in the accepted-risks list, bold markers ignored), `assert_risk_exists(n)` (panics naming the risk),
`scenario_status(scenario_gaps_raw, name) -> Option<String>` (the second cell of the table row whose first cell is `name`),
`assert_scenario_status(name, status)`, `changelog_mentions(changelog_raw, keyword) -> bool` and `assert_changelog_mentions(&[keywords])` (short
keywords: a heading word, a migration number, a variable name; never a sentence), `highest_risk(raw) -> u32`. They land FIRST (T4), then the
conversions, then the new R2 pins.

**Convert (exact pins to remove; each replacement is the structural call named).**
- `docs_usage_budgets.rs`: `project_state_has_risks_405_to_410` (six titles) -> `assert_risk_exists` x6; `scenario_gaps_marks_accounting_present`:
  the `| Team token and cost accounting, budgets | present |` cell and the phrase "token and cost budgets now exist" -> `assert_scenario_status`;
  keep `usage budget reached` (the wire refusal text) and `` `admin:usage` ``; `changelog_has_the_usage_budgets_entry` -> `changelog_mentions`
  for "Usage accounting and budgets", `0092` and the variable names.
- `docs_turn_resume.rs`: risks 411-420 titles (ten) -> `assert_risk_exists`; the `| Long-running autonomy across restarts | present |` cell and
  "no schedule misfire policy" -> `assert_scenario_status` (keep `` `KUBECLAW_TURN_MAX_RESUMES` ``); changelog: "Adapters see a second Start." and
  the heading -> keywords.
- `docs_data_governance.rs`: risks 421-428 titles -> `assert_risk_exists`; the `| Data governance | present |` cell -> `assert_scenario_status`;
  the changelog keywords except "every restore needs an operator action" (trust, keep). KEEP: the risk-33 limit "an always-active conversation
  is never aged ...", "restoring an older dump resurrects erased users and deleted conversations", every `assert_absent`.
- `docs_ecosystem.rs`: risks 429-433 titles -> `assert_risk_exists` (this also frees risk 429's text for the refresh of section 5); the
  `| Extension ecosystem (release tags, SDK) | partial |` cell and the two long evidence sentences -> `assert_scenario_status`; KEEP "tag and
  publish v0.1.0 (the maintainer's release act ...)" (the tag is the user's act: trust) and the heading-order test (already structural).
- `docs_agent_run_api.rs`: risks 434-440 titles -> `assert_risk_exists`; the `| External run-agent API | present |` cell and "accepted risks
  434-440" -> `assert_scenario_status`; PROJECT-STATE "highest accepted risk 440 (next is 441)" and CHANGELOG "risks 434-440" dropped (numbers
  that age); KEEP "no attachments on a start, no transcript, no event stream" and "Operator action to use it: two steps, closed until both are
  done." (an operator could be harmed if they went missing).
- `docs_runtime_safety.rs`: risks 441-444 titles -> `assert_risk_exists`; "highest accepted risk 444 (next is 445)" -> a derived check
  `highest_risk(PROJECT-STATE) == N` where N is the highest R2 risk (it must change anyway); the status-cell pins ("**Built on
  `fix/runtime-safety` (goal-review R1), not merged to `main`**") -> `assert_table_row` of the row only; the scenario-gaps phrases
  ("enforced by a Postgres singleton lock", "The unreferenced-blob sweep is batched", "`/healthz` fails with a 503 ...") -> `assert_scenario_status`
  plus the keyword `singleton lock`; KEEP "exits 70 without draining", "a second coordinator pod now WAITS" and "at most about 8 s" (safety).
- Keep every pin of a safety or trust statement, every `assert_absent`, every derived check; do not weaken a needle to pass (DOC-TESTS rule).

**DOC-TESTS.md** gains, in "Rules for a new one": "**Structural, not prose.** A risk, a scenario status or a CHANGELOG entry is pinned with
`assert_risk_exists`, `assert_scenario_status` and `assert_changelog_mentions` (existence, status word, a keyword), never with the exact title,
cell text or sentence; exact pins stay for safety and trust statements." Its file list gains `docs_governance.rs`. No needle-count ratchet:
`scripts/doc-test-needles.py` stays a refactor-equivalence tool (the before/after output of a conversion is NOT identical, by design; the
conversion commit says which needles went).

**New R2 pins** (`e2e/tests/docs_governance.rs`, no-cluster, registered in `e2e/gate/no-cluster.txt`): structural: risks 445-448 exist, the R2
status row, the scenario rows' statuses, a CHANGELOG keyword, `highest_risk == 448`; exact trust pins, one each: the "never expose 9002 wholesale"
sentence (G4), the risk-445 limit "ordinary chat-turn policy rows ... keep their rationale until a principal erase or audit retention" (G2),
the new "This keeps" prompt sentence (G1), and the "set `KUBECLAW_RETENTION_AUDIT_DAYS`" advice (G3).

## 8. The `packaging` CI job (G9)

`scripts/check-packaging.sh` (needs network: `cargo package` resolves the registry; needs `jq`) becomes a CI job. Files:
- `scripts/ci.sh`: usage header (`:3-16`, a `packaging` line), `JOBS` (`:45`), `job_packaging()` (echo and `run scripts/check-packaging.sh`, like
  `job_backup_scripts` `:375`), the dispatch `case` (`:393`).
- `.github/workflows/ci.yml`: header job list (`:5-18`) and size table (the measured time and target size from one local run), a `packaging` job
  (`runs-on: ubuntu-latest`, its own `timeout-minutes`, checkout, `dtolnay/rust-toolchain@stable` at the pinned toolchain, `Swatinem/rust-cache@v2`
  with the same `save-if`, `run: scripts/ci.sh packaging`), and the header statement that it needs network.
- `scripts/tests/ci_test.sh`: the job loop (`:23`) and the "six jobs" comment (`:18`) gain `packaging`.
- `e2e/tests/ci_workflows.rs` enumerates jobs from `scripts/ci.sh --list` and the workflow, so it needs no edit; it must pass.
- `README.md:93-94` (the job list), `docs/PROJECT-STATE.md:133` (the job list), `CHANGELOG.md` (one line in the operator list). The historical spec
  `2026-11-29-v2-ci-and-doc-tests.md` is not edited. `backup-scripts` already sets `REQUIRE_DOCKER=1` in `ci.sh`; nothing to change.

## 9. `CoordinatorConfig::from_lookup`, the tick knob and the retention wiring test (G10)

**Refactor.** `CoordinatorConfig::from_env` (`config.rs:536-701`, about 160 `std::env::var`/`var_os` reads) becomes
`from_lookup(lookup: &dyn Fn(&str) -> Option<std::ffi::OsString>)`; `from_env` is `Self::from_lookup(&|k| std::env::var_os(k))`. Inside, `var_os`
reads use `lookup` directly; each `std::env::var(k)` read becomes `lookup(k).and_then(|v| v.into_string().ok())`, which keeps today's behaviour
exactly (a non-UTF-8 value reads as unset for those, as `var(..).ok()` did, and `must be set` errors stay). `load()` still calls `from_env`.
`AdminOidcConfig::from_lookup`, `ListenerTlsFiles::from_lookup` and `BackgroundConfig::from_lookup` already take lookups and are fed adapters over
`lookup`. **GatewayConfig already has `from_lookup(Fn(&str) -> Option<String>)` with `from_env` delegating (`gateway/mod.rs:331,370`)**: it is
fed the same adapter and needs no change (the log expected a new variant). It is the largest code change of R2 and is mechanical: every existing
config test (`config.rs:1550-3271`) and `common/server_world.rs` stay unchanged and green.

**Doc comments.** `KUBECLAW_RETENTION_TICK_SECS` is a documented knob (`1..=3600`), not test-only: `config.rs:233` (field doc: "(test-only;
`1..=3600`)" -> "(`1..=3600`; unset: 300 s initial delay, 3600 s period)") and `config.rs:1095` (the parser doc), and INSTALL `:3010` ("**Test
only.**" removed; it says what the knob does and that a short period only makes passes more frequent, the batch limits unchanged). The other
`test-only` tick knobs (task events, capability probe) are not touched.

**Wiring test.** New test binary `crates/coordinator/tests/retention_wiring.rs` with exactly ONE `#[tokio::test]` (a process-global `serve`; the
singleton hook as needed: `Wiring.singleton_lock = false` unless the per-test database is isolated enough; per-test DB via `fresh_db`): build
`CoordinatorConfig::from_lookup` from a map (the five mandatory variables of `common/server_world.rs`: `KUBECLAW_JOB_RUNNER=none`,
`KUBECLAW_DATABASE_URL`, `KUBECLAW_CATALOG_PATH`, `KUBECLAW_KEYRING_PATH`, `KUBECLAW_BROKER_ANTHROPIC_BASE_URL`, plus
`KUBECLAW_RETENTION_AUDIT_DAYS=7`, `_TURN_DAYS=1`, `_USAGE_DAYS=1`, `KUBECLAW_RETENTION_TICK_SECS=1`); assert the parsed config; `build_wiring`
and `serve` it on the test database (the pattern of `turn_recovery_serve.rs:129-190`); back-date rows of several classes respecting each class's
minimum (an `authz_audit` row 10 days old, an ended `turn` row 3 days old, an `llm_usage` row 3 days old) plus a fresh control row of each;
wait (bounded, poll) until the old rows are gone and the controls remain; assert `retention::deleted_total("audit"|"turn"|"usage")` moved and
the `kubeclaw_retention_deleted_total` series render; trigger shutdown and join `serve`. Its module doc says why it is its own binary.

## 10. The opt-in live-restore e2e (G11)

`e2e/tests/postgres_backup.rs` gains `restoring_a_dump_over_the_live_database_brings_the_coordinator_back`, `#[test] #[ignore]`, skipped unless
`KUBECLAW_E2E_RESTORE_LIVE=1` (like `quickstart.rs`). It is not in the gate (an ignored test of an already-registered file adds no gate entry) and
is the only e2e that touches the live database.

**Preconditions (checked first, else fail with a clear message).** The shard runs nothing else (the gate is not running); the postgres-backup
component can be applied (the test reuses `render_component`, `names`, `Guard`); the coordinator Deployment exists. The database clients of the
install are the coordinator only (`deploy/base/coordinator.yaml`; `e2e/manifests` adds none: broker, adapters, dex and conduit hold no
`KUBECLAW_DATABASE_URL`); the implementer re-greps this. The `postgres-backup` CronJob, if present, is suspended for the duration.
The test first waits until no `turn` row is `running`/`queued` and no task is `running` or pending delivery (`psql_scalar`), or fails with
`HARNESS_BROKEN` (the repository's marker for a harness precondition, as the other e2e files use).

**Recovery.** Take a dump with the component's Job (the existing `wait_for_job` path); scale the coordinator to 0 and wait for no pod; run the
reference restore Job (`restore_job_json` with the live database, `PGDATABASE=kubeclaw`; the Job replaces schema `public` in one transaction,
INSTALL "Backup and restore"); scale the coordinator back to 1; wait `/readyz`; run one chat turn through the harness (`ChannelHttpProcess`
fixture) and assert a reply; release the post-restore sweep hold if the marker is set (`kubeclaw-admin volume orphans release
--expected-orphans 0`, as INSTALL step 7 says) or assert the sweep is merely held. A drop guard (always) re-applies the same dump with the same
Job if the restore did not complete, scales the coordinator back to 1 and deletes everything labelled `kubeclaw.io/e2e-test=postgres-backup`; on
any failure it prints "the shard needs `e2e/cluster-refresh.sh --reset-db`" (the fixture rows the seed created may be gone with the restore).

**Docs.** The module doc (`postgres_backup.rs:1-4`: "The live `kubeclaw` database is only ever read; restoring over a live database is covered by
`scripts/tests/postgres_backup_test.sh`") is rewritten together: the always-run test never touches the live database; the one opt-in test
restores over it. DOC-TESTS.md ("Running them") and INSTALL "Backup and restore" gain a sentence: how to run it (`cd e2e &&
KUBECLAW_E2E_RESTORE_LIVE=1 cargo test --test postgres_backup -- --ignored --nocapture --test-threads=1`, destructive for the shard). The
coordinator runs it once this cycle on shard 1, then refreshes the shard, and records the result in the PROJECT-STATE status row.

## 11. The group-budget e2e (G12)

`e2e/tests/usage_budgets.rs` gains `a_group_token_budget_refuses_the_second_member_after_the_first_spends`: two fixture users on two channel
instances (`seed_e2e_fixture` twice, two `ChannelHttpProcess`es, as the existing test does for one), a local group (`POST /admin/groups`, `PUT
/admin/groups/:name/members/:username`), a group budget (`PUT /admin/usage/budgets` with `{"subject": {"group": g}, "metric": "tokens", "period":
"day", "limit": 1}`); user one's first turn is answered; user two's first turn is refused with `usage budget reached (group <g>, day); resets
at <RFC 3339>` (the text of `usage.rs:706`; the same adapter-wrapping tolerance as the existing test); `GET /admin/usage/budgets` shows the group
budget `spent >= limit`. Cleanup by a drop guard: the budget, the group, the memberships and both users' usage rows (the existing
`reset_usage_state` extended to the second user). It runs in the same file, so the existing registration and `affected.map` entries cover it.

## 12. The startup keep-forever INFO line (G13)

Three classes default to keep forever (audit, task results, agent runs) and so does conversation retention; outbox (30), turn (30) and usage
(90, daily 400) have defaults. `retention::spawn` (`retention.rs:489`) calls a new pure `keep_forever_classes(&RetentionSettings) ->
Vec<&'static str>` (class names with days `0`, using the `CLASSES` and `conversation` names) and logs once at INFO: `retention: classes kept
forever (no age limit set): audit, task_result, agent_run, conversation; see KUBECLAW_RETENTION_*_DAYS`; nothing is logged when the list is
empty. Defaults do not change. Unit tests: the pure function over default settings (the four) and over all-set (empty). The implementer greps
`crates/coordinator/tests` and `e2e/tests` for tests that capture or pin startup logs (`log capture`, `loop="retention"`) and confirms none breaks.

## 13. Status files (G14)

- `docs/PROJECT-STATE.md`: a status row "**Governance, docs and tests (goal-review remediation R2)**" after the R1 row (`:142`) with the live-restore
  run result; a "Current numbers" bullet (migration `0097`, no proto change; highest accepted risk 448 (next is 449); no new variables, one documented
  knob (`KUBECLAW_RETENTION_TICK_SECS`), the `packaging` job); risks (the highest existing is 444, `:2524`): **445** the rationale scrub scope
  (rows reachable via run id or approval turn id; policy-path rows keep theirs until a principal erase or audit retention; audit rows of
  already-pruned approvals; the per-conversation audit scan cost); **446** the agent-run API shares the admin listener (exposure needs a filtering
  proxy; 9002 also serves `/authenticate` and `/admin/*`); **447** prose pins remain where they guard trust statements (edits to those sentences
  still need a test edit); **448** the live-restore e2e is opt-in and not in the gate, so the recovery path is exercised only when someone runs it.
  Risks 81 and 429 refreshed (section 5).
- `docs/scenario-gaps.md`: the data-governance row (`:71`) and the external run-agent API row (`:73`) updated; statuses stay `present`.
- `CHANGELOG.md` `[0.1.0]` "Operator changes" (`:72`): one entry after the R1 one (`:90`): rationale scrub and `rationale_scrubbed`, the `/forget-me`
  prompt text, the identity-row and survivor docs, the documented `KUBECLAW_RETENTION_TICK_SECS`, the startup INFO line, the `packaging` job; no
  migration.
- `docs/DOC-TESTS.md`: section 7.

## 14. Tests at three levels

**Unit:** `keep_forever_classes`; the `from_lookup` parity (default config and one representative variable set equal through `from_env` and
`from_lookup`; a non-UTF-8 value still reads as unset for a `var` read); the `support_docs` helpers in `docs_support_selftest.rs`; the policy
deny row without rationale.

**Integration (database):** the store scrub tests and counts (section 2); `channel_service.rs` native-path tombstone refusal; `admin_user_erase.rs`
and `self_erase.rs` JSON and prompt; `agent_run_api_routes.rs` approvals-key test; `docs_admin_api.rs` derived keys; `retention_wiring.rs`; the
existing config tests unchanged.

**e2e (cluster):** `self_erase.rs` tightened to the pinned refusal; `usage_budgets.rs` group budget; `retention.rs` ten series; the opt-in
`postgres_backup.rs` live restore (run once by the coordinator, not in the gate); the no-cluster doc tests (`docs_governance.rs` and the six
converted files) and `scripts/ci.sh docs`.

## 15. Residual risks (PROJECT-STATE 445-448)

- Rationale on ordinary chat-turn policy rows survives a conversation-only erase until a principal erase or `KUBECLAW_RETENTION_AUDIT_DAYS`;
  operators with `KUBECLAW_TOOL_RATIONALE` on and no audit retention keep it indefinitely (445).
- A conversation erase of a conversation with runs or approvals uses the `0097` partial indexes; their first build blocks writes during the upgrade (445; INSTALL "Upgrading").
- The agent-run API exposure needs an operator-built filtering proxy; a wholesale 9002 exposure is a documented mistake, not prevented (446).
- Prose pins remain for trust statements, so editing those sentences still costs a test edit (447).
- The live-restore path is exercised only on request (448).
- The refusal wording of an erased user's later messages differs by scheme (a documented fact, not a fix).


## Errata (review)

- Migration `0097` (partial indexes for the rationale scrub) was added in review; the conversation-erase audit scrub runs as two UPDATEs (by run id, then by turn id) and the `approval_request` scrub also matches `agent_run_id`. Erases retry their transaction up to 3 times on `40P01`/`40001`.
