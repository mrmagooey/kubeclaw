# v2 store boundary

Status: approved r1 with conditions (auto-develop; the conditions are applied below). Cycle 6 of the 2026-11-29
architectural-review programme (integration branch `programme/arch-review`).

## 1. Request

User, verbatim: "Deliver all the architectural fixes using auto-develop, then fix all the docs, then sequentially fix the
partial and absent status scenarios". Finding addressed: "The store boundary leaks. About 130 raw `sqlx` call sites sit in 43
coordinator files outside `crates/store`, so a schema change has to be audited across the whole coordinator." and
"`crates/policy/src/sql.rs` also queries RBAC tables directly."

Survey (2026-11-30): about 108 production call sites in 41 coordinator files and 6 in `crates/policy/src/sql.rs`; about 17
tables. Test-only SQL: about 2,100 sites in test files and in-source test modules.

Constraints: no behaviour change; existing conventions; the full e2e gate before merge.

## 2. Decision log

| # | Question | Chosen | Why | Conf. |
|---|---|---|---|---|
| S1 | Scope | Every SQL statement in the PRODUCTION code of `crates/coordinator/src` and `crates/policy/src` moves into `kubeclaw-store`. SQL in test files and in `#[cfg(test)] mod` blocks stays. | The finding is about production code; test setup SQL is legitimate | high |
| S2 | Module layout | New store modules: `quota` (quota_bucket), `authz_grants` (the policy engine's loaders), `fixture` (the `seed-e2e-fixture` transaction; its module doc says it exists for test fixtures and is not a production API), `db` (`ping`, `now`). User-table lookups go into the existing `rbac.rs`, next to `create_user` and `set_user_status`; no new user module. Every other statement goes into the existing module for its table (task, service, secret_meta, registry, conversation, audit, identity, channel instance). | One module per table family; one home for the user table | high |
| S3 | Executors and transactions | A transaction owned by coordinator code that runs only its own SQL (quota, the seed fixture) moves whole into one store function taking `&PgPool`. The two mixed transactions (`parked_notice.rs` ~59-80; `task/agent.rs` ~812-850) stay owned by the coordinator; their own statements become store functions taking `&mut PgConnection`, called with the caller's transaction, so atomicity and order are unchanged. Single statements outside transactions take `impl PgExecutor<'_>`. | Atomicity exactly as before | high |
| S4 | Duplicates | Sites share a store function only when their SQL text is identical. Otherwise each meaning gets its own precisely named function. Deliverable: a table in section 4 listing every moved site with its before-SQL and the function it now calls. | Merging near-duplicates could change authorization or erase behaviour | medium |
| S5 | Guard | A source-scan test in `kubeclaw-coordinator` and `kubeclaw-policy` (reusing the test-module cut function from the cycle-2 scanners in `admin/access.rs`, not a new one; an item-level `#[cfg(test)]` is not cut) fails when production code contains a call to `sqlx::query`, `query_as`, `query_scalar`, `query!`, `query_as!`, `query_scalar!`, `raw_sql` or `QueryBuilder`, or a string literal (normal, multi-line or raw) that starts with a SQL verb (SELECT, INSERT, UPDATE, DELETE, WITH) and also contains a structural keyword (FROM, INTO, SET, WHERE, VALUES, RETURNING). Zero exceptions once the cycle is done. Meta-tests prove each form is detected, including `sqlx::query("SELECT 1")` and a raw multi-line literal, and that a message such as `"DELETE rules..."` is not. The failure message points at the rule in the store crate docs. `sqlx` stays a dependency for the pool and transaction types. | Precise and cheap; clippy's disallowed-methods would flag the test sites | medium |
| S6 | Behaviour | Verbatim move: SQL text, bind order, result mapping and call-site error handling unchanged (checklist: unique-violation and other `sqlx::Error` inspections at call sites keep working; the quota advisory-lock key string and `hashtextextended` call move byte for byte; the agent transaction's `SET LOCAL` statements and its `deadline_at > now()` predicate move verbatim). No optimisations. | It is a boundary move | high |
| S7 | Tests | New store modules get store integration tests for non-trivial functions: quota (check-and-consume, put-bucket, concurrent put-bucket and consume under the advisory lock), user list paging, the authz grant loaders. The store function used by the agent transaction is tested inside a transaction on a pool of size 1 (a hidden acquisition would hang or fail). A moved query with no covering test gets a store test. Existing suites pass with edits limited to imports and call paths. | Moved code keeps its coverage | medium |
| S8 | Docs | The rule in `crates/store/src/lib.rs` module docs; a CHANGELOG entry; the guard's failure message. | Discoverable | medium |

## 3. Notes

Applied from the review: `rbac.rs` as the user table's home; tighter literal rule and call-name rule; zero exceptions; the
consolidation table as a deliverable; the locking checklist; the pool-of-one test; fixture module labelled.
