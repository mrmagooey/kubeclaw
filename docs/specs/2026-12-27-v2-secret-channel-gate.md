# v2 the `/secret` command needs the channel's ceiling on weakly authenticated channels

Status: design. Paths are relative to the repository root. It changes one decision in the coordinator (whether a `/secret` message is honoured), one fixed refusal text, one audit reason and the documents that describe them. It adds no migration, no environment variable, no manifest member, no proto field, no RBAC rule seeded by the product, no network rule and no chart value. It is a behaviour change for installs that take `/secret` on a `none` or `adapter_attested` channel (section 8).

## 1. Context and request

A user stores a key for a service by sending `/secret <name>` (a preview of where the key will go) and `/secret <name> <key>` in a direct conversation. The coordinator consumes the message before the model and writes the key as that user's key for the service, bound to the service's host. From then on every tool and capability call of that user, on every channel, authenticates to that service with the stored key.

On a channel whose scheme is `none` or `adapter_attested` the sender is whatever the adapter says it is: the identity is the adapter's `native_identity`, resolved to a linked user by exact match. Such a channel's turns are capped by the protected roles `unverified-ceiling` and `attested-ceiling`, which ship empty, so an identity that arrives on it can call nothing. The `/secret` command is not under that cap. A message that names a linked user's identity can replace that user's stored key for a service, and the preview tells the sender the host, port and path of the user's services. The replaced key is then used by the user's calls on strongly verified channels as well. A compromised adapter, or an adapter that takes the identity from its caller (the reference HTTP adapter does), can therefore redirect a victim's tool traffic to an account of the attacker's, and can read what the victim's assistant sends there.

The decision: on a `none` or `adapter_attested` instance the `/secret` command is honoured only when the instance's capped ceiling already holds the invoke grant on the existing audit resource `secret:user`. Both ceilings ship empty, so the command is off by default on such channels (Signal and IRC are the usual ones) and an operator turns it back on, per channel type or per instance, with one grant in two roles. The schemes `oidc_jwt`, `matrix_event` and `signed_webhook` are unchanged. The user confirmed this default: `/secret` is off by default on Signal and IRC.

Not part of this change: the adapter-asserted `conversation_kind` on the verified-text schemes (section 9), the tool hints that tell a user to send `/secret`, and any change to how a stored key is used.

## 2. Facts the design rests on (verified in the tree)

- **Interception.** `crates/coordinator/src/channel/inbound_prep.rs` `prepare_admit`: when `control == Control::None` and the first word of the effective text is `/secret`, the message is consumed as `Admit::Secret(SecretAttempt::new(command, verified.principal, direct, inbound, idem))`. The attempt carries the resolved principal, the adapter's DIRECT flag, the conversation reference, the platform message id and the idempotency key; it carries no scheme. `Verified` (`crates/coordinator/src/channel/mod.rs`) has `weak: bool`, true exactly for `Verification::None` and `Verification::AdapterAttested`; the link-code interception and the self-erase attempt already read it, the `/secret` attempt does not.
- **Handler.** `crates/coordinator/src/secrets/chat.rs` `handle_attempt(chat, pool, instance_id, redaction_declared, attempt)`: (0) `chat == None` answers `NOT_CONFIGURED`; (1) `user_is_enabled_human` (anonymous, pending, disabled and service principals answer `NOT_LINKED`; a database error answers `TRY_AGAIN`); (2) not DIRECT answers `GROUP_REFUSAL` with the audit row `deny` / `refused;reason=not_direct`; (3) a malformed form answers its fixed text; `SecretCommand::Usage` answers the usage text; (4) service resolution, then the preview or the store. There is no scheme test, no `PolicyEngine` call and no ceiling read. The audit helper writes `insert_identity_audit(pool, Some(user), "secret:user", verdict, reason, Some("channel:<instance>"))` into `authz_audit`; it writes `deny` / `refused;reason=not_direct` and `allow` / `preview;service=<id>` rows today.
- **Refusals add a revoke note.** The closure `refuse` appends `REVOKE_ADVICE` when the message was not DIRECT and was not a usage or preview form (a value may have been pasted into a group chat). Refusals before the group check use it; `GROUP_REFUSAL` already says so itself.
- **Call site.** `crates/coordinator/src/channel/mod.rs` `handle_inbound_body`, arm `Admit::Secret`: `record_seen` on the message's own key, `mark_consumed_secret`, the best-effort `send_redact`, then `crate::secrets::chat::handle_attempt(secret_chat.as_deref(), &deps.pool, &instance_id, declared, attempt)`. `deps` is the `TurnDeps`, which holds `policy: Arc<dyn PolicyEngine + Send + Sync>`. The reply is `Reply::Ack` for `SecretReply::Ack` and `Reply::Error { code: SECRET_REFUSED_CODE, message }` for `SecretReply::Refused`. The message was redacted and marked consumed before the handler runs, so a refusal needs no extra step to keep the text out of the model, the history and the logs.
- **The ceiling is readable without a user grant.** `PolicyEngine::channel_ceiling(&ChannelInstanceId) -> anyhow::Result<CeilingReport>` returns `{ raw, capped, cap_role }` and writes no audit row (`crates/policy/src/engine.rs`, `SqlPolicyEngine` in `sql.rs`). `raw` is every permission of the roles bound to the instance (`role_binding` with `subject_kind = 'channel_instance'`); `capped` is `raw` narrowed by the cap role, which is the instance's own `ceiling_role` when set and otherwise `unverified-ceiling` (scheme `none`) or `attested-ceiling` (scheme `adapter_attested`). The narrowing is the intersection, so a resource is in `capped` only when a grant of the raw set and a grant of the cap role overlap on it. The trait default answers the typed `Unsupported` error. Every call reads Postgres; nothing is cached.
- **Matching.** `PermissionSet::allows(Verb::Invoke, "secret:user")` uses `crates/policy/src/resource.rs` `matches_pattern`: kinds must be equal, and a name of `*` covers every name of that kind. So `secret:user` and `secret:*` cover `secret:user`; `secret:other` does not; a grant of another kind (`tool:*`, `admin:*`) does not; a bare `*` is not a resource string (`valid_resource_string` requires `kind:name`) and covers nothing. `valid_resource_string` is shape-based, so `kubeclaw-admin role put` accepts `secret:user` and `secret:*` today.
- **Nothing seeds the grant.** Migration `0023` seeds `unverified-ceiling` and `0033` seeds `attested-ceiling`, both empty; no migration, chart or deploy manifest binds a role holding `secret:user` or `secret:*` to a channel instance. The effective gate on a stock install is therefore closed on the two weak schemes.
- **Who is weak.** `reference/channel-device` (the in-repo `adapter_attested` vehicle, instance `device-e2e`) and `reference/channel-irc` (scheme `none`; it sends `conversation_kind: 0`, so a `/secret` from it is already refused as "not direct"). Signal-style transports, whose adapter holds the cryptographic session, are `adapter_attested` (INSTALL section 11a). The Matrix adapter is `matrix_event` and the e2e `matrix.rs` sends `/secret` from a room, which stays on the unchanged verified path.
- **Existing e2e files that send `/secret` on the weak device instance.** `e2e/tests/secret_backends.rs` and `e2e/tests/capability_user_credentials.rs` key services through the device instance (`DEVICE_INSTANCE`, scheme `adapter_attested`). Each builds a role bound to the instance and to its users and widens the global `attested-ceiling` with the same resources (the two halves of the intersection). Neither names `secret:user`.
- **Function-length ratchet.** `handle_inbound_body` is a baselined function (326 lines in `scripts/fn-length-baseline.txt`); the baseline only shrinks, so the call site may not grow by a line. `crates/coordinator/src/secrets/chat.rs`, `crates/coordinator/src/channel/mod.rs`, `crates/coordinator/src/channel/inbound_prep.rs` and `crates/coordinator/tests/secret_chat.rs` are in `scripts/fmt-baseline.txt`.
- **Docs.** `docs/INSTALL.md` section 11 (the `none` cap), section 11a (the `adapter_attested` cap, with the `group_policy` bullet that says "Link-code redemption and `/secret` stay DM-only"), "Per-instance ceiling role (`ceiling_role`)", and "Letting users add their own services" ("How a user adds a key"); `docs/channel-adapter-guide.md` section 14; accepted risk 249 and 424 in `docs/PROJECT-STATE.md`. The highest accepted risk is 591.

## 3. Requirements

| # | Area | Requirement |
|---|---|---|
| SG1 | Scope | The gate applies to a `/secret` message on an instance whose scheme is `none` or `adapter_attested` (`Verified.weak`). On `oidc_jwt`, `matrix_event` and `signed_webhook` the handler's decisions, texts and audit rows are unchanged. Nothing else changes: stored keys keep working on every channel, `/secret` on a verified scheme, link-code redemption, self-erasure and the model's own tools. No migration, no environment variable, no manifest member, no proto field, no chart value, no rule seeded by the product. |
| SG2 | Resource | The grant that opens the gate is `invoke` on the existing resource `secret:user` (the name the audit row already uses), held in the instance's capped ceiling. `secret:*` covers it. No new resource name, manifest member or variable. A constant `SECRET_RESOURCE = "secret:user"` in `secrets/chat.rs` is used by the audit helper and the gate, so the two cannot drift. |
| SG3 | Predicate | A pure function `secret_allowed(weak: bool, capped: &PermissionSet) -> bool` returns `!weak || capped.allows(Verb::Invoke, SECRET_RESOURCE)`. The decision is read from `CeilingReport.capped` only: not `raw`, not the user's own grants, not the user's groups. A user needs no new grant of their own; the operator decides per channel. |
| SG4 | Ceiling read | For a weak attempt the handler calls `deps.policy.channel_ceiling(&ChannelInstanceId(instance_id))` once per attempt. Nothing is cached in the coordinator, so a change of either role takes effect on the next message, on every replica. The call writes no audit row of its own. |
| SG5 | Fail closed | A failed read (a database error, or an engine without a ceiling report) answers the existing text `Not stored. Something went wrong; try again later.` (`TRY_AGAIN`), logs `/secret consumed` with `outcome = "ceiling_unavailable"` and the error, writes no audit row and stores nothing. It never falls through to the store. |
| SG6 | Position | In `handle_attempt`, the gate runs right after the enabled-human check and before the DIRECT check, the form check, the usage text, service resolution, the preview and the store. A weak caller without the grant therefore learns nothing about services (no usage text, no preview with host, port or path, no "unknown service"), and no preview is recorded. An unlinked, pending, disabled or anonymous sender still gets `NOT_LINKED` first, as today, and an unconfigured install still answers `NOT_CONFIGURED` first. |
| SG7 | Refusal | The refusal is the fixed text `Keys cannot be set from this channel. Use a verified channel or ask your operator.`, returned as `SecretReply::Refused`, so the end carries the existing code `secret_refused`. When the message was not DIRECT and was not a usage or preview form, the existing `REVOKE_ADVICE` is appended by the same `refuse` closure (the result then ends with ` If you pasted a key in a group conversation, revoke it at the provider.`). The text never echoes the typed service name or value. |
| SG8 | Audit | A refusal writes one `authz_audit` row: principal the linked user, resource `secret:user`, verdict `deny`, reason `refused;reason=channel_not_verified`, via `channel:<instance>` (the existing `audit` helper). It is written once per refused message, whatever the form. A message the gate lets through writes the rows it writes today and no extra one. |
| SG9 | Attempt | `SecretAttempt::new` gains a `weak: bool` parameter after `direct`, stored in a private field and read by `handle_attempt`; `prepare_admit` passes `verified.weak`. There is no second verification and no re-derivation from the instance in the handler. |
| SG10 | Handler input | `handle_attempt` takes the coordinator's `&TurnDeps` in place of `&PgPool` (it reads `deps.pool` and `deps.policy`), so the call site keeps its line count (the function-length baseline of `handle_inbound_body` may not grow). The handler stays the one entry point and every path still ends in a coordinator-authored reply. |
| SG11 | Opt-back | An operator keeps `/secret` on a weak instance by putting `{"verb": "invoke", "resource": "secret:user"}` (or `secret:*`) in BOTH the role bound to the channel instance and the cap role of that instance (`attested-ceiling`, `unverified-ceiling`, or the instance's `ceiling_role`), because the effective ceiling is the intersection of the two. One grant is not enough, in either place. A ceiling that already holds `secret:*` in both roles enables it with no change; the documents say so. The guarded `role put` and `binding create` verbs apply as for any grant: the acting operator must hold an admin superuser grant or cover `invoke secret:user` themselves. |
| SG12 | Texts | The documents carry the exact texts of section 4: the refusal, the INSTALL sentence, the keep-it-on recipe, the guide paragraph, the CHANGELOG entries and the accepted risks. |
| SG13 | HA | The ceiling is read from Postgres on every attempt and no clock is involved, so replicas agree. The preview store stays per replica (already documented under "Per-coordinator limits"); a refused message records no preview. |
| SG14 | Risks | Accepted risk 249 is reworded and one risk is added (number 592 on the branch that merges first; section 5.3). |
| SG15 | Tests | Unit, integration, docs and cluster tests as in section 6, each branch of the predicate and each refusal covered with a positive control, and each guard mutation-checked. |
| SG17 | Service tools | The built-in tools `kubeclaw/service_add` and `kubeclaw/service_remove` change a user's services and stored keys, so on a `none` or `adapter_attested` instance they follow the same rule as `/secret`: they run only when the instance's capped ceiling holds `invoke secret:user` (same `channel_may_set_keys` and `secret_allowed`, no new authorization path). A failed read of the scheme or the ceiling refuses (fail closed, the tool's existing try-again sentence). The refusal is the tool's existing error shape carrying `CHANNEL_REFUSAL`, with one `authz_audit` deny row (resource `service:add` or `service:remove`, reason `refused;reason=channel_not_verified`, via `channel:<instance>`). `kubeclaw/services_list` only reads and is unchanged. Verified schemes are unchanged. |
| SG16 | Out of scope | The items of section 9. |

## 4. Behaviour

### 4.1 The gate

```rust
/// The resource a `/secret` attempt is audited against and the weak-channel gate asks for.
pub(crate) const SECRET_RESOURCE: &str = "secret:user";

/// A `/secret` message on a weak scheme is honoured only when the instance's capped ceiling holds `invoke secret:user`.
pub(crate) fn secret_allowed(weak: bool, capped: &kubeclaw_policy::PermissionSet) -> bool

pub(crate) const CHANNEL_REFUSAL: &str =
    "Keys cannot be set from this channel. Use a verified channel or ask your operator.";
```

In `handle_attempt`, after the `Ctx` is built (so `audit` is available) and before step 2:

1. `if attempt.weak`, read the ceiling: `deps.policy.channel_ceiling(&ChannelInstanceId(instance_id.to_string())).await`. On `Err`: log, `return refuse(TRY_AGAIN)`.
2. If `!secret_allowed(weak, &report.capped)`: `tracing::info!(outcome = "channel_not_verified", "/secret consumed")`, `audit(&c, "deny", "refused;reason=channel_not_verified")`, `return refuse(CHANNEL_REFUSAL)`.
3. Otherwise continue with the DIRECT check unchanged.

The helper that reads and decides is a separate small async function (`channel_may_set_keys`), so `handle_attempt` stays short.

### 4.2 What the user sees

| Case | Reply |
|---|---|
| Weak channel, no grant, any `/secret` form, DIRECT | `Keys cannot be set from this channel. Use a verified channel or ask your operator.` (code `secret_refused`) |
| Weak channel, no grant, a store form, not DIRECT | the same text followed by ` If you pasted a key in a group conversation, revoke it at the provider.` |
| Weak channel, no grant, `/secret` alone or `/secret <name>` (usage, preview), not DIRECT | the refusal text only (no revoke note: no key was pasted) |
| Weak channel, grant in both roles | exactly today's behaviour |
| Verified scheme | exactly today's behaviour |
| Unlinked, pending, disabled or anonymous sender | `Not stored. This account is not linked to an enabled KubeClaw user.` (unchanged, first) |
| Ceiling cannot be read | `Not stored. Something went wrong; try again later.` |

The message is consumed in every case: never sent to the model, never stored in the history, redacted where the adapter declared redaction, and `inbound_consumed_secret` set, exactly as before.

### 4.3 Operator text (INSTALL)

Sections 11 and 11a and "Letting users add their own services" each carry the sentence:

> `/secret` is accepted from a `none` or `adapter_attested` channel only when both the instance's role and the cap role grant `invoke secret:user`. Without it the message is refused with a fixed text.

Section 11a gains a bullet "Keeping `/secret` on this channel" and section 11 a pointer to it. The bullet states the default, the reason in one sentence (an adapter on these schemes asserts who is writing, so it could replace a linked user's key that their calls on every channel then use), the two grants and the commands:

```bash
# the cap: add the grant to the cap role (re-GET it first: PUT replaces the whole set)
kubeclaw-admin role get attested-ceiling
kubeclaw-admin role put attested-ceiling --file /tmp/attested-ceiling.json   # keep every permission, add {"verb":"invoke","resource":"secret:user"}

# the channel side: a role holding it, bound to the instance
echo '{"permissions": [{"verb": "invoke", "resource": "secret:user"}]}' > /tmp/signal-secret.json
kubeclaw-admin role put signal-secret --file /tmp/signal-secret.json
kubeclaw-admin binding create --role signal-secret --subject-kind channel_instance --subject signal-main
```

For a `none` instance the cap role is `unverified-ceiling` (or the instance's `ceiling_role`). It also states: a user needs no grant of their own; `secret:*` works the same; existing stored keys keep working; a stricter alternative is to keep `/secret` off and let users add keys on a verified channel (a web or Matrix session) or through `kubeclaw-admin secret`; and that granting it accepts the new accepted risk (5.3).

### 4.4 Adapter guide (section 14)

A new paragraph before the numbered list: on a channel whose manifest declares `verification` `none` or `adapter_attested` the coordinator consumes `/secret` as described but refuses it with the text of 4.2 unless the operator granted `invoke secret:user` in the instance's ceiling (`docs/INSTALL.md`); show the text to the user as with any `secret_refused`; the DIRECT rule below still applies on top. The pointer near the top of the guide (the bullet "Credentials pasted in chat (`/secret`): read section 14") gains a half sentence: "and a weak scheme needs the operator's grant".

## 5. Docs and accepted risks

### 5.1 Where

- `docs/INSTALL.md`: sections 11, 11a (the bullet), the `group_policy` bullet's "`/secret` stay DM-only" (add: and need the ceiling grant on this scheme), "Letting users add their own services" ("How a user adds a key"), and a line in the upgrade notes of the release (INSTALL's "Upgrading" list) that `/secret` stops working on Signal and IRC channels until the operator adds the grant.
- `docs/channel-adapter-guide.md`: section 14 and the pointer bullet (4.4).
- `CHANGELOG.md` `[Unreleased]`: under `### Security`: "`/secret` is honoured from a `none` or `adapter_attested` channel only when the instance's capped ceiling holds `invoke secret:user`: before, an adapter on those schemes could replace a linked user's stored key for a service, which that user's calls on every channel then used (PROJECT-STATE risks 249 and 592)." Under `### Changed`: "Operator change (behaviour): `/secret` is off by default on `none` and `adapter_attested` channels (Signal, IRC). The message is consumed and answered with `Keys cannot be set from this channel. Use a verified channel or ask your operator.` and an `authz_audit` deny row with reason `refused;reason=channel_not_verified`; nothing is stored or previewed. To keep it, add `invoke secret:user` to the channel instance's role and to the cap role (INSTALL, section 11a). Keys already stored keep working."
- `docs/PROJECT-STATE.md`: a status row, a "Current numbers" bullet (no migration, no variable, no RBAC rule, no network rule, no chart value; one new audit reason; one new fixed refusal text), risk 249 reworded, risk 592 added.
- `docs/DOC-TESTS.md`: the new docs test; `e2e/gate/no-cluster.txt`: `docs_secret_channel_gate`; `e2e/gate/affected.map`: the sources that run `secret_ceiling` (5.4); `e2e/gate/baseline-durations.txt`: a line for `secret_ceiling`.

### 5.2 Risk 249, reworded

> 249. **`conversation_kind` is adapter-asserted.** The "direct only" rule for pasting a key has the same trust as `dm_only` (risk 236): a lying adapter can have a key accepted from a group. On a `none` or `adapter_attested` channel a key is accepted at all only when the operator put `invoke secret:user` in the instance's ceiling (risk 592).

### 5.3 Risk added

> 592. **An operator who grants `secret:user` to a weakly authenticated channel lets its adapter replace a linked user's stored key (secret channel gate).** On a `none` or `adapter_attested` instance whose capped ceiling holds `invoke secret:user`, `/secret` is honoured for the identity the adapter asserts, so a compromised adapter, or one that takes the identity from its caller, can store its own key as a linked user's key for any service they have, and that user's calls on every channel then use it. The default is off; granting it is the operator's acceptance, as for self-erasure on these channels (risk 424). A ceiling that already holds `secret:*` in both roles enables it with no change.

Numbering: 592 is the next free number on the base this was written against. Other branches in flight also take 592 and above. The second branch to merge renumbers its risks and the pins that name them (section 6.5), in the same commit as its merge.

### 5.4 Gate files

`e2e/gate/affected.map`: add `secret_ceiling` to the `crates/coordinator/src/secrets*` rule and to the `crates/coordinator/src/channel/*` rule. The file selects itself (`e2e/tests/<x>.rs` is built into the gate). `secret_ceiling` does not reach a host fixture (it needs only the coordinator and the device vehicle), so it is not in `e2e/gate/shard1-only.txt`; the two files that do (`secret_backends`, `capability_user_credentials`) already are.

## 6. Tests

### 6.1 Unit (no database)

- `crates/coordinator/src/secrets/chat.rs`:
  - `secret_allowed_table`: `weak = false` with an empty set, with `secret:user` and with an unrelated grant is allowed (verified schemes never need the grant); `weak = true` with an empty set is refused; with `invoke secret:user` allowed; with `invoke secret:*` allowed; with `read secret:user` (wrong verb) refused; with `invoke secret:other`, `invoke tool:*`, `invoke admin:*` refused; with `invoke secret:user` among others allowed.
  - `channel_refusal_text_is_fixed`: the constant equals the text of 4.2 and contains no `{`; the refuse closure appends the revoke note only for a non-DIRECT store form (control: DIRECT and a non-DIRECT preview get none).
  - `secret_resource_is_the_audit_resource`: the constant is `secret:user` (a source scan over `chat.rs` that the audit helper passes the constant, not a literal).
- `crates/coordinator/src/channel/inbound_prep.rs`: the two existing `/secret` tests still pass unchanged (`prepare_admit` intercepts on a `none` instance, whatever the ceiling: the gate is in the handler, not the interception); add `a_weak_instance_marks_the_attempt_weak_and_a_verified_one_does_not` over `oidc_jwt` and `none` instances, reading the attempt's flag through a `pub(crate) fn weak(&self) -> bool`.
- `crates/store/src/rbac.rs`: `valid_resource_string_accepts_secret_user_and_secret_wildcard` (`secret:user`, `secret:*` accepted; `secret:` and `*` rejected), so a role put with the grant needs no validation change.
- `crates/policy/src/resource.rs`: `secret_user_matching` (`secret:user` and `secret:*` cover `secret:user`; `secret:other`, `tool:*`, `*` do not).

### 6.2 Integration (real Postgres): `crates/coordinator/tests/secret_chat.rs`

The harness `H::start` keeps its signature and gains the grant by default (a role bound to the instance holding `invoke secret:user`, and the same permission in the cap role of its scheme), so the existing tests keep testing the verified-or-granted path unchanged. A new `H::start_with(scheme, grants)` takes the manifest `verification` (`none` or `adapter_attested`) and `Grants { instance_role: bool, cap_role: bool, wildcard: bool }`. Cases that need no channel (a verified scheme, a failing ceiling read) call `handle_attempt` directly with a `TurnDeps` from `common::test_deps`.

- `a_weak_instance_without_the_grant_refuses_and_stores_nothing` over `none` and `adapter_attested`: `/secret acme <key>` (DIRECT) ends `secret_refused` with exactly `Keys cannot be set from this channel. Use a verified channel or ask your operator.`; the writer double has no call; `secret_meta` has no row; the fake LLM saw no request and the history has no message; exactly one `authz_audit` row with resource `secret:user`, verdict `deny`, reason `refused;reason=channel_not_verified`, via `channel:<instance>`; the reply never contains the key or the service name. Control: the same message after the grant is stored.
- `the_refusal_hides_the_service_and_records_no_preview`: `/secret acme` (preview) and `/secret` (usage) on the ungranted weak instance both answer the refusal (no host, no usage text); after the grant, `/secret acme` previews, and a store then succeeds, while on the ungranted instance a store sent after a preview that was recorded earlier by the granted state is refused (the grant is read on every message): grant, preview, remove the grant, store: refused and nothing written.
- `a_weak_group_paste_gets_the_refusal_and_the_revoke_note`: a non-DIRECT store form on the ungranted weak instance answers the refusal plus ` If you pasted a key in a group conversation, revoke it at the provider.`, is redacted and stores nothing; a non-DIRECT preview gets the refusal without the note.
- `both_halves_of_the_ceiling_are_needed`: only the instance role holds the grant: refused; only the cap role holds it: refused; both: allowed; both through `secret:*`: allowed; an instance with its own `ceiling_role` holding the grant and the install-wide cap role empty: allowed; the same override role without the grant while the install-wide cap holds it: refused; each state checked as `none` and `adapter_attested` (the cap role differs: `unverified-ceiling`, `attested-ceiling`; widening one never opens the other scheme).
- `a_wrong_grant_does_not_open_it`: `invoke secret:other`, `read secret:user` and `invoke tool:*` in both halves: refused.
- `a_non_weak_attempt_ignores_the_ceiling`: `handle_attempt` called directly with an attempt built with `weak = false` (what `prepare_admit` builds for `oidc_jwt`, `matrix_event` and `signed_webhook`) and an empty ceiling stores the key, the policy engine is not asked (a wrapper that counts `channel_ceiling` calls sees none), and no `channel_not_verified` row exists. The existing `signed_webhook.rs` `/secret` tests keep passing untouched.
- `an_unlinked_sender_still_gets_not_linked_first`: on the ungranted weak instance an unlinked, a pending and a disabled sender get `Not stored. This account is not linked to an enabled KubeClaw user.`, not the gate text; an unconfigured `SecretChat` still answers `NOT_CONFIGURED`.
- `a_ceiling_read_failure_fails_closed`: a policy engine whose `channel_ceiling` errors (a small wrapper over `SqlPolicyEngine`, called through `handle_attempt` directly) answers `Not stored. Something went wrong; try again later.`, writes no audit row and stores nothing; the engine's default (`Unsupported`) behaves the same. Control: the same wrapper without the failure stores after the grant.
- `the_grant_takes_effect_on_the_next_message_and_its_removal_too`: the same conversation, grant added between two messages (refused then stored), then removed (refused).
- `stored_keys_keep_working_after_the_gate_closes`: a key stored while granted is still returned to a tool dispatch on that instance after the grant is removed (the broker path is unchanged; the test asserts the metadata row and the service lookup are untouched).
- Existing tests that must still pass unchanged: `p1_secret_never_reaches_model_history_audit_or_logs` (its audit count is of the granted path), `a_duplicate_delivery_stores_once`, `an_unconfigured_installation_still_consumes_the_message`.
- Role validation: in `crates/coordinator/tests/admin_roles.rs`, `a_role_with_secret_user_is_accepted` (`role put` with `secret:user` and with `secret:*` answers 200 and the permissions read back).

### 6.3 Source scans

`crates/coordinator/tests/secret_gate_source_scan.rs`: in `handle_attempt`'s source the call of the gate precedes the first use of `direct`, `resolve_service` and `preview`; the only `Admit::Secret(` construction in `inbound_prep.rs` passes `verified.weak`; every non-test `SecretAttempt::new(` call has six arguments (the test in `channel/mod.rs` that builds one is updated with it); each scan has a positive control (a synthetic source that violates it).

### 6.4 Mutation checks (the implementer runs each and records the failing test)

- `secret_allowed` returns `true` always: `secret_allowed_table` and the integration refusal test fail.
- `secret_allowed` ignores `weak` (checks the grant for every scheme): `a_verified_scheme_is_unchanged` fails.
- The gate reads `raw` instead of `capped`: `both_halves_of_the_ceiling_are_needed` fails (cap-only and instance-only cases).
- The gate is moved after the DIRECT check or after the form check: `the_refusal_hides_the_service_and_records_no_preview` and `a_weak_group_paste_gets_the_refusal_and_the_revoke_note` fail, and the source scan fails.
- A failed read falls through to the store: `a_ceiling_read_failure_fails_closed` fails.
- The audit reason or verdict is changed: the audit assertion fails.
- `prepare_admit` passes `false` for `weak`: the weak-flag unit test and the refusal test fail.
- The refusal text is changed by one character: the exact-text assertions and the docs test fail.

### 6.5 Docs tests (no cluster): `e2e/tests/docs_secret_channel_gate.rs`

Listed in `e2e/gate/no-cluster.txt`; string presence in the shipped documents, whitespace-normalised, like `docs_task_state_visibility.rs`:

- INSTALL: the sentence of 4.3 appears in section 11a, in "Letting users add their own services" and (as a pointer) in section 11; the bullet "Keeping `/secret` on this channel" with `secret:user`, `secret:*`, both roles, `attested-ceiling`, `unverified-ceiling`, `ceiling_role` and the two command blocks; the upgrade-note line.
- The guide: section 14 names the weak schemes, the grant and the refusal text.
- The refusal text and the audit reason in the docs are compared with the constants in `crates/coordinator/src/secrets/chat.rs` (the test reads the source and extracts `CHANNEL_REFUSAL` and the reason string).
- PROJECT-STATE: the status row, the "Current numbers" bullet, risk 249 containing `risk 592`, risk 592 naming the feature and `secret:user`, `highest_risk(...) >= 592`.
- CHANGELOG: the Security and Changed entries; DOC-TESTS and the gate list name the file.
- The words and identifiers the shipped docs avoid, over the new text (the helper the other docs tests use).
- Pins that move when risk 592 lands: `e2e/tests/docs_runtime_safety.rs` (highest accepted risk), `e2e/tests/docs_governance.rs` (the range and the highest), and `e2e/tests/install_render.rs` (the first unused risk number and its list of files that pin risks). Re-check with `grep -n 'highest_risk\|unexpected risk' e2e/tests/*.rs` before editing. These are the lines the second branch to merge changes again.

### 6.6 Cluster e2e

`e2e/tests/secret_ceiling.rs` (new, serial, device instance; needs only the coordinator and the device vehicle, no secret backend fixture because it uses the usage form):

- `a_weak_channel_refuses_secret_until_both_roles_grant_it`: precondition step removes `secret:user` from `attested-ceiling` and unbinds any role of its own from `device-e2e`. The seeded user sends `/secret` (DIRECT) through the vehicle: the reply carries error code `secret_refused` and the text of 4.2; one `authz_audit` row (resource `secret:user`, `deny`, reason `refused;reason=channel_not_verified`, via `channel:device-e2e`) exists. Then, through the real admin CLI: add the grant to `attested-ceiling` only: still refused; bind a role holding it to the instance: the same message now answers the usage text (`To store a key for a service:`), no error code. Remove the cap grant: refused again (the removal takes effect on the next message). A `secret:*` grant in both halves answers the usage text. The test removes its own grants and binding on exit (a drop guard), so the files that need the grant (below) set it themselves.
- `a_group_secret_on_the_weak_instance_gets_the_refusal_and_the_revoke_note`: the vehicle sends kind `group` with a store form (`/secret acme sk-e2e-group`); the reply is the refusal followed by the revoke note. A bare `/secret` in a group gets the refusal alone (no value was pasted; 4.2).
- `a_stored_key_still_works_when_the_grant_is_removed` is not added: it needs the secret backend fixture, which `secret_backends.rs` owns; that file gains one step (below).
- The existing `e2e/tests/matrix.rs` `/secret` path (a `matrix_event` room) is the cluster control that the verified scheme is unchanged; it stays as it is and must pass.

Existing files that key services through the weak device instance now need both halves of the grant, so they add `secret:user` where they already set up their roles: in `e2e/tests/secret_backends.rs` the role built by `set_mode` (bound to the user and to `DEVICE_INSTANCE`) gains `secret:user` and its `CEILING` constant gains `"secret:user"` for the `attested-ceiling` widening; in `e2e/tests/capability_user_credentials.rs` the role `ROLE` gains `secret:user` and its `CEILING` constant gains it too, and the restore at the end of that file (`set_ceiling(&[], CEILING)`) removes it again. `secret_backends.rs` also gains `a_key_stored_while_granted_keeps_working_when_the_grant_is_removed`: after a store and a successful call, the grant is removed from the cap role (a second `/secret` attempt is refused) and the same tool call still reaches the upstream with the stored key; the grant is restored in the file's cleanup.

All cluster files are compile-checked on the host that writes them (`cd e2e && cargo test --test secret_ceiling --test secret_backends --test capability_user_credentials --no-run`) and run by the controller on the e2e cluster only. The `/secret`-bearing files are run once with the change (the whole `secret_backends`, `capability_user_credentials`, `device_identity`, `matrix`, `secret_ceiling` and `attachment_names` files; the last sends `/secret` through a `none` instance and now gets the refusal instead of the usage text, which its assertions do not depend on); the gate selects them through `affected.map`.

## 7. Implementation order

(1) The gate: constants, `secret_allowed`, `channel_may_set_keys`, the `SecretAttempt` field and parameter, the `handle_attempt` change, the call-site argument, the `prepare_admit` argument, and the unit and integration tests with the harness change. (2) Docs, risks, CHANGELOG, DOC-TESTS, gate files and the docs test, with the pins that move. (3) The cluster test file, the two existing files' grants, the gate and baseline lines, and the whole-workspace checks.

## 8. Rollout

One release, no migration. Replicas can be upgraded one at a time: a replica without the gate still honours `/secret` on weak channels, so during a rolling upgrade the behaviour depends on which replica answers (the same window as any other behaviour change); finish the upgrade before relying on it.

This is a behaviour change. An install that takes `/secret` on a Signal or IRC channel today, and has not put `secret:user` in both roles, stops accepting keys there at upgrade, with the refusal text above. Users keep every key already stored. The upgrade note and the CHANGELOG say so, with the two-grant recipe for operators who want the command kept.

## 9. Out of scope and residuals

- **`conversation_kind` on the verified-text schemes.** An adapter on `matrix_event` or `signed_webhook` can still assert DIRECT for a group message; the direct-only rule has the trust of `dm_only` (risk 249). Not changed here.
- **The hints that name `/secret`.** The texts a tool returns when a key is missing ("This needs your key for <name> - in a direct message send `/secret <name>`") are unchanged. On a weak channel without the grant they lead to the refusal; the user then has to use a verified channel. Making the hint depend on the channel is a follow-up.
- **Granting the service tools to a weak channel.** `service_add` and `service_remove` are refused on a weak instance unless `invoke secret:user` is held in both roles (SG17), so an operator who grants `tool:kubeclaw/service_remove` to such a channel does not thereby let its adapter delete a linked user's services and keys or re-point a service name. Once the operator also grants `secret:user` there, the adapter can remove and re-add services as well as replace keys (risk 592). `services_list` stays available.
- **A per-instance switch.** There is no manifest member or instance field for this; the ceiling grant is the switch, so one role binding decides per instance and the cap role decides per scheme.
- **Replacing a key through the admin surface.** `kubeclaw-admin secret` and the admin routes are not affected; they need their own grants.
- **IRC direct messages keyed by nick, and the other adapter-trust items.** Separate changes.
