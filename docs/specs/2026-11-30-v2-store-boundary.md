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

## 4. Implementation notes

Every production SQL site the guard (`crates/coordinator/src/sql_boundary_tests.rs`) found at the start of the cycle moved:
113 sites, 40 in T1 and 73 in T2. Line numbers are the old file's (T1: the tree at `3eb2411d`; T2: at `5f02e9bb`). SQL is
abbreviated to its opening text plus table and predicate; the moved text is byte-identical except for indentation inside
the Rust source. `rbac` = `kubeclaw_store::rbac`, and so on.

### 4a. Moved sites

T1 (one transaction or one loader per store function):

| Old file:line | Before-SQL (abbreviated) | Store function now called |
|---|---|---|
| coordinator/src/quota.rs:113 | `SELECT tokens::float8, capacity::float8, refill_per_second::float8, … FROM quota_bucket WHERE principal = $1 AND kind = $2 AND channel_instance_id IS NULL FOR UPDATE` | `quota::check_and_consume` (private `load_and_lock_principal_bucket`) |
| coordinator/src/quota.rs:132 | same columns, `quota_bucket WHERE channel_instance_id = $1 AND kind = $2 AND principal IS NULL FOR UPDATE` | `quota::check_and_consume` (`load_and_lock_channel_bucket`) |
| coordinator/src/quota.rs:152 | `UPDATE quota_bucket SET tokens = $1::float8::numeric, updated_at = now() WHERE principal …` | `quota::check_and_consume` (`consume_principal_bucket`) |
| coordinator/src/quota.rs:170 | `UPDATE quota_bucket SET tokens = … WHERE channel_instance_id …` | `quota::check_and_consume` (`consume_channel_bucket`) |
| coordinator/src/quota.rs:333 | `INSERT INTO quota_bucket (principal, kind, tokens, capacity, refill_per_second) … ON CONFLICT DO NOTHING` | `quota::ensure_principal_bucket` |
| coordinator/src/quota.rs:381, 387, 397, 413, 429, 439, 455 | `SELECT pg_advisory_xact_lock(hashtextextended($1, 0))`; `SELECT tokens::float8 FROM quota_bucket … FOR UPDATE`; `UPDATE quota_bucket SET capacity = …`; `INSERT INTO quota_bucket (principal \| channel_instance_id, …)` | `quota::put_bucket` (one transaction; advisory key string unchanged) |
| coordinator/src/quota.rs:486, 495 | `DELETE FROM quota_bucket WHERE principal = $1 AND kind = $2 AND channel_instance_id IS NULL` / `… WHERE channel_instance_id = $1 AND kind = $2 AND principal IS NULL` | `quota::delete_bucket` |
| coordinator/src/quota.rs:526 | `SELECT u.username AS principal_username, qb.channel_instance_id, … FROM quota_bucket qb LEFT JOIN "user" u ON u.id = qb.principal ORDER BY qb.kind, …` | `quota::list_buckets` |
| policy/src/sql.rs:192 | `WITH user_groups AS (SELECT group_id::text … FROM group_member WHERE user_id = $1::uuid) SELECT rp.verb, rp.resource FROM role_permission rp JOIN role_binding rb … WHERE user or group subject` | `authz_grants::user_and_group_grants` |
| policy/src/sql.rs:219 | `SELECT cm.verification FROM channel_instance ci JOIN channel_manifest cm ON cm.type = ci.type WHERE ci.id = $1` | `authz_grants::channel_verification` |
| policy/src/sql.rs:240 | `SELECT ceiling_role FROM channel_instance WHERE id = $1` | `authz_grants::channel_ceiling_role_override` |
| policy/src/sql.rs:253 | `SELECT rp.verb, rp.resource FROM role_permission rp JOIN role r ON r.id = rp.role_id WHERE r.name = $1` | `authz_grants::named_role_permissions` |
| policy/src/sql.rs:273 | `SELECT rp.verb, rp.resource FROM role_permission rp JOIN role_binding rb … WHERE rb.subject_kind = 'channel_instance' AND rb.subject_id = $1` | `authz_grants::channel_ceiling_grants` |
| policy/src/sql.rs:345 | `SELECT status = 'active' FROM "user" WHERE id = $1::uuid` | `rbac::user_active_status` |
| coordinator/src/bin/kubeclaw-coordinator.rs:1884-2217 (17 sites) | the `seed-e2e-fixture` transaction: `DELETE FROM role WHERE id IN (…)`, `DELETE FROM "user" WHERE username = $1`, `DELETE FROM channel_instance WHERE id = $1`, the two `INSERT INTO channel_manifest …` texts, `INSERT INTO channel_instance …`, `INSERT INTO "user" …`, `INSERT INTO identity …`, `INSERT INTO tool_manifest … ON CONFLICT`, `INSERT INTO capability_manifest … ON CONFLICT`, `INSERT INTO role …`, `INSERT INTO role_permission …` (2), `INSERT INTO role_binding …` (2), `SELECT id FROM role WHERE name = $1` | `fixture::seed_e2e_fixture` (one transaction, statement order unchanged; private `grant_resource`) |
| coordinator/src/readiness.rs:101 | `SELECT 1` | `db::ping` |
| coordinator/src/admin/mod.rs:281 | `SELECT now()` | `db::now` |

T2 (single statements unless marked; every function takes `impl sqlx::PgExecutor<'_>` unless it says `&mut PgConnection`):

| Old file:line | Before-SQL (abbreviated) | Store function now called |
|---|---|---|
| coordinator/src/activity/mod.rs:1001 | `SELECT kind FROM conversation WHERE id = $1` | `conversation::conversation_kind` |
| coordinator/src/activity/mod.rs:1018 | `SELECT username FROM "user" WHERE id = $1` | `rbac::username_by_id` |
| coordinator/src/admin/agent_routes.rs:243 | `SELECT id FROM "user" WHERE username = $1` | `rbac::user_id_by_username` |
| coordinator/src/admin/api_key_routes.rs:47 | `SELECT id, kind FROM "user" WHERE username = $1` | `rbac::user_id_kind_by_username` |
| coordinator/src/admin/api_key_routes.rs:165 | `SELECT status FROM "user" WHERE id = $1` | `rbac::user_status_by_id` |
| coordinator/src/admin/approval_routes.rs:42 | `SELECT id, username FROM "user" WHERE id = ANY($1)` | `rbac::usernames_by_ids` |
| coordinator/src/admin/approval_routes.rs:63 | `SELECT id FROM "user" WHERE username = $1` | `rbac::user_id_by_username` |
| coordinator/src/admin/audit_routes.rs:113 | `SELECT id FROM "user" WHERE username = $1` | `rbac::user_id_by_username` |
| coordinator/src/admin/binding_routes.rs:114 | `SELECT cm.verification, ci.ceiling_role FROM channel_instance ci JOIN channel_manifest cm … WHERE ci.id = $1` | `registry::channel_verification_and_ceiling_role` |
| coordinator/src/admin/binding_routes.rs:162 | `SELECT id FROM "user" WHERE username = $1` | `rbac::user_id_by_username` |
| coordinator/src/admin/binding_routes.rs:385 | `SELECT id, username FROM "user" WHERE id = ANY($1)` | `rbac::usernames_by_ids` |
| coordinator/src/admin/catalog_drift.rs:45 | `SELECT name FROM service WHERE owner_user_id IS NULL` | `service::operator_service_names` |
| coordinator/src/admin/conversation_routes.rs:49 | `SELECT id FROM "user" WHERE username = $1` | `rbac::user_id_by_username` |
| coordinator/src/admin/conversation_routes.rs:165 | `SELECT id, kind, status FROM "user" WHERE username = $1` | `rbac::user_id_kind_status_by_username` |
| coordinator/src/admin/mod.rs:906 | `SELECT status = 'active', status_changed_at FROM "user" WHERE id = $1` | `rbac::user_session_state` |
| coordinator/src/admin/mod.rs:998 | `SELECT id, username, status, created_at, status_changed_at FROM "user" WHERE ($1::text IS NULL OR username > $1) … ORDER BY username LIMIT $2` | `rbac::list_users_page` |
| coordinator/src/admin/mod.rs:1035 | `SELECT username FROM "user" WHERE id = $1` (`fetch_one`) | `rbac::username_by_id` (None mapped to `RowNotFound` at the call site) |
| coordinator/src/admin/mod.rs:1083 | `SELECT id FROM "user" WHERE username = $1` | `rbac::user_id_by_username` |
| coordinator/src/admin/quota_routes.rs:71 | `SELECT id FROM "user" WHERE username = $1` | `rbac::user_id_by_username` |
| coordinator/src/admin/registry_routes.rs:252 | `SELECT name FROM capability_manifest WHERE name = ANY($1)` | `registry::existing_capability_names` |
| coordinator/src/admin/registry_routes.rs:282 | `SELECT name FROM service WHERE owner_user_id IS NULL` | `service::operator_service_names` |
| coordinator/src/admin/registry_routes.rs:1255 | `SELECT ci.id, r.name FROM channel_instance ci JOIN role_binding rb … JOIN role r … WHERE ci.type = $1 ORDER BY ci.id, r.name` | `registry::channel_instance_roles_of_type` |
| coordinator/src/admin/sandbox_routes.rs:491 | `SELECT name FROM service WHERE owner_user_id IS NULL` | `service::operator_service_names` |
| coordinator/src/admin/schedule_routes.rs:73 | `SELECT id FROM "user" WHERE username = $1` | `rbac::user_id_by_username` |
| coordinator/src/admin/secret_routes.rs:439 | `SELECT id, username FROM "user" WHERE id = ANY($1)` | `rbac::usernames_by_ids` |
| coordinator/src/admin/service_routes.rs:76 | `SELECT id, username FROM "user" WHERE id = ANY($1)` | `rbac::usernames_by_ids` |
| coordinator/src/admin/service_routes.rs:86 | `SELECT key, count(*) FROM secret_meta WHERE owner_user_id IS NOT NULL AND key = ANY($1) GROUP BY key` | `secret_meta::per_user_key_counts` |
| coordinator/src/admin/service_routes.rs:274 | `SELECT id FROM "user" WHERE username = $1` | `rbac::user_id_by_username` |
| coordinator/src/admin/task_routes.rs:95 | `SELECT id FROM "user" WHERE username = $1` | `rbac::user_id_by_username` |
| coordinator/src/admin/task_routes.rs:124 | `SELECT username FROM "user" WHERE id = $1` | `rbac::username_by_id` |
| coordinator/src/admin/turn_routes.rs:60 | `SELECT id FROM "user" WHERE username = $1` | `rbac::user_id_by_username` |
| coordinator/src/admin/turn_routes.rs:71 | `SELECT id, username FROM "user" WHERE id = ANY($1)` | `rbac::usernames_by_ids` |
| coordinator/src/admin/turn_routes.rs:120 | `SELECT username FROM "user" WHERE id = $1` | `rbac::username_by_id` |
| coordinator/src/admin/user_routes.rs:58 | `SELECT id, username, status, created_at, status_changed_at FROM "user" WHERE username = $1` | `rbac::user_row_by_username` |
| coordinator/src/admin/user_routes.rs:135 | `SELECT id FROM "user" WHERE username = $1` | `rbac::user_id_by_username` |
| coordinator/src/admin/user_routes.rs:237 | `SELECT id FROM "user" WHERE username = $1` | `rbac::user_id_by_username` |
| coordinator/src/admin/user_routes.rs:401 | `SELECT id, status, kind FROM "user" WHERE username = $1` | `rbac::user_id_status_kind_by_username` |
| coordinator/src/admin/user_routes.rs:459 | `SELECT id FROM task WHERE principal = $1 AND status = 'running'` | `task::running_task_ids_of_principal` |
| coordinator/src/admin/user_routes.rs:530 | `SELECT id FROM service WHERE owner_user_id = $1` | `service::service_ids_owned_by` |
| coordinator/src/admin/user_routes.rs:546 | `SELECT key FROM secret_meta WHERE owner_user_id = $1` | `secret_meta::keys_owned_by` |
| coordinator/src/auth/local.rs:63 | `SELECT id, password_hash, status, kind FROM "user" WHERE username = $1` | `rbac::user_login_row_by_username` |
| coordinator/src/auth/signed_webhook.rs:411 | `SELECT m.verification_config, i.verification_credential, i.verification_namespace FROM channel_instance i JOIN channel_manifest m … WHERE i.id = $1` | `registry::signed_webhook_config` |
| coordinator/src/channel/auth.rs:46 | `SELECT credential_ref FROM channel_instance WHERE id = $1` | `registry::channel_instance_credential_ref` |
| coordinator/src/channel/device.rs:157 | `SELECT needs_relink FROM identity WHERE provider = $1 AND subject = $2` | `identity::needs_relink_flag` |
| coordinator/src/gateway/mod.rs:903 | `SELECT kind, status, token_epoch FROM "user" WHERE id = $1` | `rbac::user_kind_status_token_epoch` |
| coordinator/src/hook_notice.rs:30 | `SELECT EXISTS(SELECT 1 FROM channel_instance WHERE id = $1)` | `registry::channel_instance_exists` |
| coordinator/src/identity_link.rs:132 | `SELECT EXISTS(SELECT 1 FROM "user" WHERE id = $1 AND kind = 'human')` | `rbac::user_is_human` |
| coordinator/src/identity_link.rs:303 | `SELECT EXISTS(SELECT 1 FROM "user" WHERE id = $1 AND status = 'active' AND kind = 'human')` | `rbac::user_is_active_human` |
| coordinator/src/identity_link.rs:453 | `SELECT username FROM "user" WHERE id = $1` (`fetch_one`) | `rbac::username_by_id` (None mapped to `RowNotFound` at the call site) |
| coordinator/src/parked_notice.rs:64 | `SELECT EXISTS(SELECT 1 FROM channel_instance WHERE id = $1), EXISTS(SELECT 1 FROM conversation WHERE channel_instance_id = $1 AND conversation_ref = $2)` | `conversation::channel_instance_and_conversation_exist` (`&mut PgConnection`, the caller's transaction) |
| coordinator/src/principal_claims.rs:198 | `SELECT kind FROM conversation WHERE channel_instance_id = $1 AND conversation_ref = $2` | `conversation::conversation_kind_by_ref` |
| coordinator/src/registration.rs:103 | `SELECT status FROM "user" WHERE id = $1` | `rbac::user_status_by_id` |
| coordinator/src/schedule/mod.rs:523 | `SELECT status = 'active' FROM "user" WHERE id = $1` | `rbac::user_is_active` |
| coordinator/src/schedule/mod.rs:547 | `SELECT EXISTS(SELECT 1 FROM channel_instance WHERE id = $1)` | `registry::channel_instance_exists` |
| coordinator/src/schedule/mod.rs:687 | `INSERT INTO authz_audit (principal, verb, resource, verdict, reason, created_at) VALUES ($1, 'invoke', $2, 'deny', $3, now())` | `audit::insert_schedule_deny_audit` |
| coordinator/src/secrets/chat.rs:434 | `SELECT EXISTS(SELECT 1 FROM "user" WHERE id = $1 AND status = 'active' AND kind = 'human')` | `rbac::user_is_active_human` |
| coordinator/src/secrets/lifecycle.rs:81 | `SELECT owner_user_id FROM secret_meta WHERE key = $1 AND owner_user_id IS NOT NULL` | `secret_meta::owners_of_key` |
| coordinator/src/secrets/lifecycle.rs:169 | `SELECT id FROM service WHERE status = 'deleting' ORDER BY updated_at, id LIMIT $1` | `service::deleting_service_ids` |
| coordinator/src/secrets/lifecycle.rs:191 | `SELECT s.id FROM service s WHERE s.owner_user_id IS NOT NULL AND s.status <> 'deleting' AND NOT EXISTS (… "user" …) … LIMIT $1` | `service::orphaned_service_ids` |
| coordinator/src/secrets/lifecycle.rs:220 | `SELECT m.owner_user_id, m.key FROM secret_meta m WHERE … updated_at < now() - make_interval(secs => $2) AND (NOT EXISTS user OR NOT EXISTS service) … LIMIT $1` | `secret_meta::stray_user_keys` |
| coordinator/src/secrets/lifecycle.rs:251 | `UPDATE secret_meta SET updated_at = now() WHERE owner_user_id = $1 AND key = $2` | `secret_meta::touch_user_key` |
| coordinator/src/secrets/notice.rs:37 | `SELECT EXISTS(SELECT 1 FROM channel_instance WHERE id = $1)` | `registry::channel_instance_exists` |
| coordinator/src/secrets/resolve.rs:137 | `SELECT status = 'active' FROM "user" WHERE id = $1` | `rbac::user_is_active` |
| coordinator/src/task/agent.rs:813 | `SET LOCAL lock_timeout = '2s'` | `task::set_local_attempt_timeouts` (`&mut PgConnection`) |
| coordinator/src/task/agent.rs:814 | `SET LOCAL statement_timeout = '5s'` | `task::set_local_attempt_timeouts` (same call, second statement) |
| coordinator/src/task/agent.rs:815 | `SELECT status, deadline_at > now() FROM task WHERE id = $1 FOR UPDATE` | `task::lock_status_within_deadline` (`&mut PgConnection`) |
| coordinator/src/task/delivery.rs:489 | `SELECT EXISTS(SELECT 1 FROM channel_instance WHERE id = $1)` | `registry::channel_instance_exists` |
| coordinator/src/task/store_result.rs:171 | `INSERT INTO authz_audit (principal, verb, resource, verdict, reason, via, agent_run_id, created_at) VALUES ($1, 'invoke', $2, $3, $4, 'tool_output_rules', $5, now())` | `audit::insert_tool_output_rule_audit` |
| coordinator/src/turn/channel_output.rs:138 | `SELECT kind FROM conversation WHERE id = $1` | `conversation::conversation_kind` |
| coordinator/src/turn/mod.rs:4074 | `SELECT status = 'active' FROM "user" WHERE id = $1` | `rbac::user_is_active` |
| coordinator/src/turn/mod.rs:5382 | `INSERT INTO message (conversation_id, role, content) SELECT $1, 'tool', $2 WHERE NOT EXISTS (… role = 'tool' AND content->0->>'tool_use_id' = $3 AND id > $4)` | `conversation::insert_tool_result_unless_answered` |
| coordinator/src/turn/mod.rs:5880 | `INSERT INTO authz_audit (principal, resource, verb, verdict, reason, turn_id) VALUES ($1, $2, $3, 'allow', $4, $5)` | `audit::insert_turn_cancel_audit` |
| coordinator/src/turn/tools.rs:546 | `SELECT name, image, description, args_json_schema::text AS schema_text, … FROM tool_manifest` | `registry::load_tool_manifest_sql_rows` (row struct `ToolManifestSqlRow` moved with it) |

Each T2 function returns the raw `sqlx::Error` and the old result shape (`fetch_optional` -> `Option`, `fetch_all` ->
`Vec`, `fetch_one` EXISTS -> `bool`), so call sites keep their own mapping (`AdminError::internal`, `no_body`, `internal`,
`erase_internal`, `store`/`incomplete`, `SignedWebhookReject::ConfigInvalid`, the warn-and-degrade arms). Two former
`fetch_one` sites share a `fetch_optional` function with identical SQL and map `None` to `sqlx::Error::RowNotFound`
themselves, which is what `fetch_one` returned. The synthetic tool_result insert returns `rows_affected()` instead of the
query result; the call site adds it as before. No existing `audit::insert_audit*` writes the same columns and values as
any of the three moved audit inserts (columns, the `via` literal and the `created_at` default differ), so each got its
own function next to them.

### 4b. Consolidations (one store function, several former sites, identical SQL)

| Store function | Shared SQL | Former sites |
|---|---|---|
| `rbac::user_id_by_username` | `SELECT id FROM "user" WHERE username = $1` | 13: agent_routes:243, approval_routes:63, audit_routes:113, binding_routes:162, conversation_routes:49, admin/mod.rs:1083, quota_routes:71, schedule_routes:73, service_routes:274, task_routes:95, turn_routes:60, user_routes:135, user_routes:237 |
| `rbac::username_by_id` | `SELECT username FROM "user" WHERE id = $1` | 5: activity/mod.rs:1018, admin/mod.rs:1035, task_routes:124, turn_routes:120, identity_link.rs:453 |
| `rbac::usernames_by_ids` | `SELECT id, username FROM "user" WHERE id = ANY($1)` | 5: approval_routes:42, binding_routes:385, secret_routes:439, service_routes:76, turn_routes:71 |
| `rbac::user_is_active` | `SELECT status = 'active' FROM "user" WHERE id = $1` | 3: schedule/mod.rs:523, secrets/resolve.rs:137, turn/mod.rs:4074 |
| `rbac::user_status_by_id` | `SELECT status FROM "user" WHERE id = $1` | 2: api_key_routes:165, registration.rs:103 |
| `rbac::user_is_active_human` | `SELECT EXISTS(SELECT 1 FROM "user" WHERE id = $1 AND status = 'active' AND kind = 'human')` | 2: identity_link.rs:303, secrets/chat.rs:434 |
| `registry::channel_instance_exists` | `SELECT EXISTS(SELECT 1 FROM channel_instance WHERE id = $1)` | 4: hook_notice.rs:30, schedule/mod.rs:547, secrets/notice.rs:37, task/delivery.rs:489 |
| `service::operator_service_names` | `SELECT name FROM service WHERE owner_user_id IS NULL` | 3: catalog_drift.rs:45, registry_routes:282, sandbox_routes:491 |
| `conversation::conversation_kind` | `SELECT kind FROM conversation WHERE id = $1` | 2: activity/mod.rs:1001, turn/channel_output.rs:138 |

Kept apart on purpose (near-duplicates, different SQL): `rbac::user_active_status` (T1, `$1::uuid` text bind) vs
`rbac::user_is_active` (uuid bind); `user_id_kind_status_by_username` vs `user_id_status_kind_by_username` (column order);
`user_is_human` vs `user_is_active_human`; `conversation_kind` vs `conversation_kind_by_ref`. Store functions that
already held an identical statement inside a larger function or transaction (`task::principal_is_active`, the
`channel_instance` EXISTS inside `registry::rotate_channel_instance_credential`/`delete_channel_instance`, the username
lookups inside `rbac`/`identity` transactions, the `needs_relink` read inside `identity::apply_fingerprint`) were left
untouched; they have other result shapes or run inside their own transactions.

### 4c. The two mixed transactions

- `parked_notice.rs::deliver_one`: the coordinator still begins the transaction and runs, on it and in order,
  `approval_notice::claim_next(&mut tx)`, the access re-check, then `approval_notice::delete(&mut tx)` + commit or the
  send and `commit_delivered(tx)`. Only the re-check moved, to
  `conversation::channel_instance_and_conversation_exist(&mut PgConnection, ..)`, called with `&mut tx`; no other
  connection is acquired while the request lock is held.
- `task/agent.rs::attempt_in_tx`: the coordinator still owns the transaction, the `AGENT_ATTEMPT_TIMEOUT` bound, the
  decision logic, `agent_run::finish(&mut tx)`, `store_result::complete_in_tx(&mut tx)`, rollback and commit. Its own
  statements moved to `task::set_local_attempt_timeouts(&mut PgConnection)` (the two `SET LOCAL` statements, verbatim,
  same order, same literals) and `task::lock_status_within_deadline(&mut PgConnection, TaskId)` (the `FOR UPDATE` select
  verbatim, including `deadline_at > now()`), both called with `&mut tx` before `finish`, as before.

The store test `crates/store/tests/store_boundary.rs` runs both on a pool created with `max_connections(1)`, inside a
10 s `tokio::time::timeout`, so a hidden second acquisition fails the test instead of hanging it; `SHOW lock_timeout` /
`statement_timeout` prove the `SET LOCAL`s apply to the transaction and end with it.

### 4d. Coverage

Every moved query is exercised by `crates/store/tests/store_boundary.rs` (T2) or the T1 store tests (`quota.rs`,
`authz_grants.rs`, `fixture.rs`, `db.rs`), in addition to the coordinator suites. Before the move, two queries had no
coordinator test that observed their result: `secret_meta::per_user_key_counts` (the service list's `keys` was only
asserted as 0) and `secret_meta::touch_user_key` (the reaper's send-to-the-back after a failed stray-key delete); both are
now asserted in `service_and_secret_meta_reads_and_the_reaper_selections`.

### 4e. T1 notes

- Literal rule refinement: a literal starting with DELETE or INSERT counts as SQL only when its next word is FROM or
  INTO, so prose such as "Delete your message from this chat" is not a site (SELECT, UPDATE and WITH keep the
  any-structural-keyword rule). Meta-test `ignores_non_sql`.
- Quota decision closure: `quota::check_and_consume` owns the transaction (both `FOR UPDATE` loads, then both writes);
  the coordinator keeps the decision (refill, anonymous fail-closed, retry-after) as a closure the store calls between
  the loads and the writes. `put_bucket` keeps its advisory key `format!("quota_bucket:<subject>:..")` and its lock order
  byte for byte.
- Seed fixture: the whole transaction is `fixture::seed_e2e_fixture(&PgPool, &SeedFixture)`; the subcommand in the
  binary keeps the pool, the credential and the per-flag data resolution and passes the resolved rows.
- `crates/coordinator/tests/capability_manifest_writers.rs`: its audited-writer list now names
  `store/src/fixture.rs` instead of the binary.
- The guard ends with zero exceptions: the counted `REMAINING` list was deleted in T2 and every site fails
  `production_sql_lives_in_the_store`.
