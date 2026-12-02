# v2 structure (remediation R3a after the goal review)

Status: approved r3 (auto-develop remediation R3a after the goal review; coherent at round 3). Closes goal-review findings C3 (god-modules
regrew, no ratchet) and C2 (store schema names leak into coordinator code) of the 2026-11-29 architectural-review programme (integration
branch `programme/arch-review`). Branch `fix/structure`. Builds on `docs/specs/2026-11-30-v2-god-module-split.md` and the style of
`docs/specs/2026-12-02-v2-runtime-safety.md`.

## Request and findings

User, verbatim: "Deliver all the architectural fixes using auto-develop, then fix all the docs, then sequentially fix the partial and absent
status scenarios", then, after scenario 6: "Once finished, task fable reviewers to re review the implementations vs their stated goals".
Phase 1 goal item (5): "god-modules (turn/mod.rs run_turn_body ~800 lines, jobs/k8s.rs, run_server_inner)". Constraints: no outward action;
merge only into the local `programme/arch-review`; behaviour-preserving; YAGNI. Facts verified in the tree on this branch:

- **F-regrowth (C3).** The split was met at merge (`run_turn_body` 798 to 419, target <= 400 missed and recorded; `run_server_inner` to
  `build_wiring` 475 plus `serve` 195) and has eroded with no ratchet. Brace-counted today (comments and blanks included, signature to closing
  brace): `run_turn_body` 467 (`crates/coordinator/src/turn/body.rs:11-477`), `run_turn_inner` 278 (`turn/mod.rs:4304-4581`, 208 at merge),
  `build_wiring` 508 (`server/wiring.rs:101-608`), `serve` 265 (`server/serve.rs:75-339`). The log's own list has about 30 functions >= 200 lines;
  the largest is `kubeclaw-admin.rs::run`, 2179 lines (`src/bin/kubeclaw-admin.rs:3169-5347`), a flat CLI dispatch `match`.
- **F-status.** `docs/PROJECT-STATE.md` row "God-module split" (`:138`) carries the stale numbers (419, "build_wiring ~474").
- **F-leak (C2).** `crates/coordinator/src/admin/channel_instance_routes.rs` matches SQLSTATE `23503` (`is_unknown_type`, `:341-346`) and
  `23505` plus the index name `channel_instance_verification_credential_idx` (`is_duplicate_verification_credential`, `:365-373`) on a
  `sqlx::Error`, with `FakeDbError` unit tests (`:883-970`). `put_channel_instance` (`crates/store/src/registry.rs:1566`) already attaches typed
  payloads for `TypeChanged` (`:1515`) and `ScheduleInUse`.

## Scope

In: four targeted function splits; a function-length ratchet; the typed `put_channel_instance` conflict; docs, tests, one risk row.
Out: splitting the other ~25 functions >= 200 lines (churn without a named problem; the ratchet stops growth); `clippy::too_many_lines`
(different counting, per-fn allows); `singleton.rs`'s connection-level SQLSTATE checks (57P03/57P01/53300: not schema names); other 23503/23505
sites (store `registry.rs:464`, `capability_health.rs:114`); any behaviour change, new pub API beyond `pub(crate)`, new env var or migration.

## Decision table (effective set; S ids and the revisions r2/r3 and N1-N3 of the log collapse into T ids)

| # | Question | Chosen | Why |
|---|---|---|---|
| T1 | Scope of splitting | `run_turn_body` <= 400, `run_turn_inner` <= 210, `serve` <= 200, `build_wiring` <= 350, all as measured by the ratchet | The goal named these; the cycle-7 target stands; the rest only stops growing |
| T2 | How to split | Pure extract-function refactors in the same modules, or a sibling module for a cohesive group (`turn/body/` helpers); `pub(crate)` at most; the existing suites run unchanged; comments are never trimmed or moved to hit a number (only comments of extracted code move with it) | Behaviour-preserving, reviewable |
| T3 | `build_wiring` target | 350 is measured, not promised: the implementer first sketches the helper signatures and intermediate structs and records the result; a miss is recorded as cycle 7's was | A 508-line function of sequential `let`s may not reach 350 without artificial structs |
| T4 | Ratchet | A coordinator unit test `fn_length_ratchet` over every `crates/*/src/**/*.rs`, in `test-coordinator-lib`; baseline file `scripts/fn-length-baseline.txt`; every fn <= max(200, baseline) | Same shape as the fmt/clippy baselines; no extra compile in `lint` |
| T5 | Lexer | `lex`, `Tok`, `raw_string_start` move from `sql_boundary_tests.rs` to `source_scan.rs` as `pub(crate)`, behaviour-neutral | One lexer, not two |
| T6 | Update switch | `FN_BASELINE_UPDATE=1` (no `KUBECLAW_` prefix: `docs_env_reference`'s operator-variable guard stays untouched); shrink-only, and a missing file is an error; `FN_BASELINE_UPDATE=bootstrap` is the only way to create the file | Growth must be a visible hand edit |
| T7 | Exemption | `EXEMPT: [(key, max_len)]`, exactly `crates/coordinator/src/bin/kubeclaw-admin.rs::run` at its measured length as a CEILING; never in the baseline; a risk row | A flat dispatch match is not a god-module; the ceiling stops it growing silently |
| T8 | Numbers for docs | The test prints its full measured table (>= 150 lines) with `--nocapture`; that print is the one source of PROJECT-STATE's numbers | No second counter to drift |
| T9 | Typed store error | `put_channel_instance` keeps its `anyhow` return and attaches `PutInstanceConflict::{UnknownChannelType, VerificationCredentialInUse}`, classified in the store | Closes the schema-name leak; same pattern as `TypeChanged` |
| T10 | Classification | 23503 only with constraint `channel_instance_type_fkey` (the `channel_instance.type` FK; any other 23503 stays an ordinary error); 23505 only with constraint `channel_instance_verification_credential_idx`, any other 23505 stays an ordinary error | Preserves the existing PK-collision guard |
| T11 | Tests | Three levels (section 5); no new e2e, the full gate runs unchanged at the end of the cycle | No behaviour change |

## 1. Targets and seams per function

Seams are cuts along existing comment-delimited phases; each helper takes what the block reads and returns what later code uses.

| Function | Now | Target | Seams |
|---|---|---|---|
| `run_turn_body` (`turn/body.rs`) | 467 | <= 400 | (a) the step 6/7 prologue (`:99-170`: visible tool list, `on_attachment`, `on_turn_pre` hook seed, first-turn read) into a helper returning the visible tools, hook seed and `first_turn`; (b) the epilogue after the model loop (compaction-free tail: final reply, counters, End inputs) into a helper. About 70 lines out |
| `run_turn_inner` (`turn/mod.rs`) | 278 | <= 210 | The helpers the body already calls stay; extract the setup block before the body call and the result/trail handling after it (about 70 lines), keeping the cancel/deadline/guard drop order |
| `serve` (`server/serve.rs`) | 265 | <= 200 | (a) the listener binds (gateway, metrics: `:88-105`) into `bind_listeners(config) -> Listeners`; (b) the shutdown sequence at the end (`:292-339`: HTTP drain, loops, `shutdown_agents`, `release_leases`, lock release) into `shutdown_sequence(..)`; the phase-1 recovery order (`:165-209`) is NOT moved (its comments pin it) |
| `build_wiring` (`server/wiring.rs`) | 508 | <= 350 | By sub-phase: registry and policy (`:142-215`), verifiers and catalog (`:222-316`), turn deps (`:317-483`), admin/gateway/blob states (`:484-585`); intermediate structs such as `RegistryParts`, `VerifierSet`, `StateParts` |

**Sketch requirement (T3).** Before moving code for `build_wiring` the implementer writes the helper signatures and the intermediate structs
(names, fields, which locals cross each boundary) in the T2 commit message body, then splits, then records the measured result and any miss
there and in the PROJECT-STATE row. A miss (> 350) is not forced by trimming comments or by structs that only rename locals.

No seam may reorder awaits, drop-order-sensitive bindings (`_`-named guards "declaration order = drop order", `body.rs:59`), spawns or log lines.
Line numbers above are as verified on this branch and move during T2; re-grep first.

## 2. The ratchet

**Lexer move.** `lex`, `Tok` (made `pub(crate)`, with its variants) and `raw_string_start` move verbatim from `sql_boundary_tests.rs`
(`:39`, `:47`, `:172`) to `source_scan.rs` (compiled only for tests, `lib.rs:144-148`); `sql_boundary_tests` imports them and its meta-tests
stay green. `source_scan` gains `fn_lengths(path, src) -> Vec<FnLen { key, start, end, len }>` and the ratchet logic; the test lives in
`crates/coordinator/src/fn_length_ratchet.rs` (`#[cfg(test)] mod` in `lib.rs`, beside `sql_boundary_tests`).

**Scan set.** `<workspace>/crates/*/src/**/*.rs` found from `CARGO_MANIFEST_DIR/..`, through `production_sources` (skips out-of-line test
files) and `non_test_code` (the cut at the first `#[cfg(test)] mod`). An item-level `#[cfg(test)] fn` left by the cut is measured as production,
as the cut rule treats it today.

**Parser.** A brace stack with block kinds (`impl`, `trait`, `fn`, `mod`, `macro_rules`, `extern`, other). It recognises `fn name` followed by
generics/`(`, so fn-pointer types (`fn(u8) -> u8`) and `impl Fn(..)` in signatures are not functions; `async`, `const`, `unsafe`, `pub(..)`
prefixes are ignored. A signature ending in `;` before any body (bodiless trait methods, `extern { fn x(); }`) is skipped. The body `{` is
found past generics, the return type and any `where` clause (tracking `<>`/`()` depth). `macro_rules!` bodies are skipped. Closures and async
blocks count toward their fn; nested fns are measured separately and keyed `outer::inner`.

**Span.** From the line of the `fn` keyword to the line of the closing brace, inclusive; comments and blank lines inside are counted;
attributes and doc comments above the keyword line are not.

**Key.** Repo-relative path `crates/<c>/src/...` then `Type::fn` for impl and trait-impl methods (Type = the self type's last path segment
without generics: `impl<T> Display for Foo<T>` gives `Foo`; fallbacks: `&Foo` gives `Foo`, `[T]` gives `slice`, `Box<dyn X>` gives `Box`, tuples
give `tuple`), plain `fn` for free fns, `path::outer::inner` for nested; remaining duplicates get `#2`, `#3` in source order. Entries are keyed by
name, never by line. Inserting an earlier duplicate renumbers later ordinals and shows as new plus stale: a hand edit (said in the file header).

**Baseline file** `scripts/fn-length-baseline.txt`: a header (what the file is, the rules, the update command, the renumbering note, "shrinks
only"), then one line per function over 200: `<key> <len>`, sorted by key. A line above an entry beginning `# reason:` explains a deliberate
growth or an addition. `EXEMPT` keys never appear.

**Rules (all in one test, all messages name the key and the fix).**
1. Allowance: every non-exempt production fn has `len <= max(200, baseline)`.
2. New: a fn not in the baseline with `len > 200` fails.
3. Stale: a baseline entry whose fn is gone, now `<= 200`, or now shorter than recorded fails with "shrink the baseline" (so a stale entry
   cannot hide later growth). A rename or move shows as new plus stale: a hand edit.
4. Exact match: after update the baseline equals the measurement for the entries it keeps.
5. EXEMPT ceiling: `EXEMPT` is `[(key, max_len)]`, currently only `crates/coordinator/src/bin/kubeclaw-admin.rs::run` at its measured length;
   `len <= max_len`. Growth is a deliberate edit of the const with a reason comment. EXEMPT keys are skipped by rules 2-4 (N2).

**Bootstrap and update.** `FN_BASELINE_UPDATE=1 cargo test -p kubeclaw-coordinator --lib fn_length_ratchet` rewrites the file shrink-only: it lowers
lengths and removes entries, and it refuses and fails if any growth, new or raised entry exists (the message points at the hand edit with a
`# reason:` line). With the file ABSENT, `=1` is an error ("the baseline is missing; restore it from git, or bootstrap deliberately with
`FN_BASELINE_UPDATE=bootstrap`"): a deleted file must not reset the ratchet. `FN_BASELINE_UPDATE=bootstrap` creates the file from the
current measurement (the only time entries may be added, N1) and refuses when the file exists. The file is written atomically (temp file,
rename). The baseline is generated by the ratchet's own measurement, never copied from the scratch script `fnlen.py`; targets are
judged by the same numbers (the ratchet counts the signature line to the closing line, as the brace count above).

**Printed table.** With `--nocapture` the test prints every function over 100 lines (at least 150 lines of output today): key, length,
baseline or `-`, exempt marker. It is the single mechanism for the numbers in PROJECT-STATE (N3).

**Where it runs.** In `scripts/ci.sh test-coordinator-lib` (`scripts/test.sh -p kubeclaw-coordinator --lib --bins`), already part of CI; `lint`
is unchanged (no extra compile). No new job.

## 3. The typed store error `PutInstanceConflict`

`crates/store/src/registry.rs` gains, beside `TypeChanged`, `#[derive(Debug, PartialEq, Eq)] pub enum PutInstanceConflict { UnknownChannelType,
VerificationCredentialInUse }` with `Display` and `std::error::Error`, re-exported where `TypeChanged` is. `put_channel_instance` keeps
returning `anyhow::Result`; its two writing statements (the `UPDATE` and the `INSERT`) map the error through one private
`classify_put_instance_error(sqlx::Error) -> anyhow::Error`: SQLSTATE `23503` with `constraint() == Some("channel_instance_type_fkey")` (the FK `channel_instance.type` to `channel_manifest.type`; any
other 23503 is returned unchanged) gives `UnknownChannelType`; SQLSTATE `23505` with `constraint() ==
Some("channel_instance_verification_credential_idx")` gives `VerificationCredentialInUse`; anything else (a 23505 on the primary key included)
is returned unchanged, preserving today's guard. The classifier is a pure function over `(code, constraint)` for testability.

The route (`channel_instance_routes.rs`) downcasts `PutInstanceConflict` beside `TypeChanged`, maps `UnknownChannelType` to the same 400
(`unknown channel type ... no channel_manifest row`) and `VerificationCredentialInUse` to the same 409 and INFO log line, and deletes
`is_unknown_type`, `is_duplicate_verification_credential` and the `sqlx` imports they need. Status codes, texts and logs are unchanged.

**Test migration.** The four `FakeDbError` tests (`:934-966`) and `fake_sqlx_error` move to the store as classification tests (table: 23503
with and without a constraint; 23505 with the index name; 23505 with another or no name; another SQLSTATE) and the route gets variant-mapping
tests over `anyhow::Error::new(PutInstanceConflict::..)`. The existing database tests (`crates/coordinator/tests/admin_channel_instances.rs`,
`crates/store/tests/registry.rs`) stay and must still show the 400 and the 409 end to end.

## 4. Docs and status

- `docs/PROJECT-STATE.md`: the "God-module split" row (`:138`; the log's "row 135" is a different row, "Postgres safety net": re-grep) gets the
  numbers from the ratchet's printed table (the four targets, the exempt `run`, the count of baseline entries), drops "`build_wiring` is itself
  ~474 lines", notes the ratchet and the typed error, and states any recorded miss. A status row for this remediation beside the R1/R2 rows
  (`:146` style) and the "Current numbers" bullet (`:150` style): no migration, no proto change, no env var added (`FN_BASELINE_UPDATE` is a
  test-only switch), highest accepted risk 449 (next 450).
- Risk **449** (highest existing: 448, `:2538`): the `EXEMPT` exception, `kubeclaw-admin.rs::run` as a flat 2179-line dispatch `match`
  accepted above the 200-line rule, ceiling-checked, growth by deliberate edit. Number it in sequence after 448.
- `CHANGELOG.md`: one entry in "Operator changes" (`:72`, the `0.1.0 - unreleased` section): the function-length ratchet (test-only) and the
  unchanged API behaviour of the channel-instance PUT. `[Unreleased] / Added` ("None.") is not used.
- `docs/INSTALL.md` "Development and CI" (`:3254`): one sentence naming the ratchet, the file and the update command.
- `docs/DOC-TESTS.md`: only if the ratchet's baseline is a doc-test input (it is not): no change, unless "No exemptions" (`:60`) needs a
  cross-reference to `EXEMPT`; the implementer decides on reading it.
- `docs/specs/2026-11-30-v2-god-module-split.md`: not edited (history).
All doc line numbers are as verified now and must be re-grepped. `scripts/ci.sh docs` must stay green.

## 5. Tests

**Unit** (coordinator `--lib`, `fn_length_ratchet` module with fixture sources): nested braces; `'{'`, `"{"`, `r#"{"#`; lifetimes `'a`;
comments; a test module and an item-level `#[cfg(test)] fn`; a `macro_rules!` body; impl and trait-impl keying with generics; duplicates to
`#2`; nested fns; bodiless trait signatures; fn-pointer types and `impl Fn(..)` in signatures; `async`/`const`/`unsafe` fns; where-clauses
before the body; non-path self types; `extern` blocks; the allowance, new, stale, exact-match and EXEMPT rules and the shrink-only update on an
in-memory baseline (bootstrap creates, later growth refuses). The store's classifier table (section 3); the route's variant mapping. The real
ratchet test over the tree is the structural guard.

**Integration:** the existing suites unchanged and green: `turn_loop`, `turn_resume`, `turn_resume_recovery`, `turn_recovery`, `durable_turns`,
`usage_budgets`, `server_wiring`, `server_serve`, `startup_modes`, `singleton_serve`, `graceful_shutdown`, `retention_wiring`,
`admin_channel_instances`, store `registry`.

**e2e:** none new. The full gate runs unchanged at the end of the cycle (a refactor of the turn and serve paths): no behaviour change, so the
same files must pass with the same counts.

## 6. Residual risks

- The `build_wiring` target (350) may be missed; the miss is recorded, not forced.
- The ratchet counts physical lines, so a long function can be reshaped to dodge it (comments are not trimmed by policy, but nothing detects it).
- Keys are by path and name: a file move or rename needs a hand edit of the baseline (new plus stale); an earlier duplicate renumbers ordinals.
- `EXEMPT` hides one 2179-line function (risk 449); the ceiling stops growth, not size.
- Roughly 25 functions >= 200 lines stay, frozen at today's lengths.
- The scan covers `crates/*/src`, not `reference/` or `e2e/`; the parser is a lexer-level scan, not `syn`, so exotic syntax (a `fn` in a macro invocation) is invisible.

## 7. Achieved (as printed by the ratchet after T1-T4)

| Function | Before | Target | Achieved |
|---|---|---|---|
| `run_turn_body` | 467 | <= 400 | 367 |
| `run_turn_inner` | 278 | <= 210 | 195 |
| `serve` | 265 | <= 200 | 184 |
| `build_wiring` | 508 | <= 350 | 244 |

Every target is met; no miss to record. The ratchet table lists 108 functions of 100+ lines; the baseline holds 33 entries; `kubeclaw-admin.rs::run`
is exempt at its ceiling of 2179 (risk 449). The typed store error landed as one classifier (`classify_put_conflict`) applied to the error of
`put_channel_instance` as a whole (an `anyhow` context carrying `PutInstanceConflict`, the original error kept as the source), not per statement, so
only the `channel_instance_type_fkey` violation classifies as `UnknownChannelType` (review fix: the route's bare SQLSTATE check had also taken the
`ceiling_role` foreign key, also 23503, which the route's own role pre-check already answers with 400, so a race there is now an ordinary error).
