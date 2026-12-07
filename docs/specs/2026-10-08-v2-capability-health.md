# KubeClaw v2 — capability health and readiness (interface gap G6c)

> Amended by `docs/specs/2026-10-30-v2-typed-tool-failures.md`: a capability granted whole and omitted for health now produces a model-visible health note (4.11), and a failed
> capability call reaches the model as `capability tool {name} failed: {code}`, not `{e}` (4.7), keeping only the capability's own JSON-RPC message (`failed: {code}: {message}`) (4.7). The statements below that an unreachable capability
> is silently dropped and that the model sees `failed: {e}` describe the behaviour before that change.

STATUS: APPROVED — auto-develop round 2 (round 1 rejected, round 2 approved,
2026-10-08). Base: `v2` @ `0fdad60b` (G6b merged). Roadmap:
`docs/plans/2026-10-04-v2-interface-gaps-roadmap.md` (G6 row, split by G6a's spec and
again by G6b's spec; this is the G6c health half). Adds ONE table (migration 0032), ONE
module pair in the coordinator (`capability/health.rs`, `capability/probe.rs`), ONE
typed error in `HttpMcpClient`, ONE optional identity-token claim and ONE
`KeyRing` method. It changes no wire contract a capability relies on except that a
capability now also receives a periodic `initialize` + `tools/list` carrying a probe
identity token (section 8).

Binding authority: `docs/specs/2026-09-12-v2-architecture-design.md` (7.2: a
capability outage must not fail a turn; fail open on enumeration, closed per call),
the G6a spec (workload identity; the probe uses the SAME network path as calls) and the
G6b spec (decision 0: "G6c = capability health/readiness").

## 1. Goal and non-goals

The user: *"Kubeclaw needs to have the interfaces designed so that these third party
systems can safely be used by channels and other capabilities, and so that any llm usage
required by the capability can run safely through kubeclaw."* The standing instruction
is "keep developing until all gaps addressed"; the aim is foundational interfaces for a
wide range of agentic usage.

**Problem (verified at `0fdad60b`).** There is no notion of capability health anywhere.
Every turn issues one `initialize` + `tools/list` per authorized capability, concurrently,
under a 10 s phase budget (`CAPABILITY_LISTING_BUDGET`, `turn/tools.rs:361`; call
timeout 30 s, `capability/mod.rs:24`). A dead or black-holed capability therefore
(a) makes every turn wait up to 10 s before the LLM is reached, (b) when it outlasts the
budget, silently drops ALL capability tools for that turn (`tools.rs` budget arm), and
(c) otherwise silently loses only its own tools with a `tracing::warn!`. The gateway's
`/mcp` `tools/list` does the same (`gateway/mcp.rs:370`). The operator can learn of it
only from coordinator logs, or from the model "not having" a tool. `GET
/admin/registry/capabilities[/:name]` returns the stored manifest and nothing else.

**Goal.** Operator-visible capability health and a circuit breaker, so an unreachable
externally-deployed (or in-cluster) capability degrades predictably instead of silently
stalling turns:

1. a background prober keeps a health state per registered capability;
2. real traffic (listings, calls, hooks) contributes transport-level evidence for free;
3. a capability that is `unreachable` is not dialled by either tool-listing path, so
   turns stay fast and the listing budget is not eaten;
4. `GET /admin/registry/capabilities[/:name]` and the CLI show the state and why.

**Non-goals** (section 19 lists them again): telling the model about health (prompt
surface; the tool simply is not offered); metrics export (no metrics stack in the
repo); mTLS coordinator-to-capability (R212); a broker ingress policy or per-source
exchange limiter (R214); an admission-enforced capability egress variant (R215);
gating `tools/call` or hooks on health; a half-open dial from the turn path; a
`PUT`-time reachability warning (R216: `PUT` stays offline-tolerant); readiness of
tool Jobs or channels.

> Note: superseded by tool-exec C2-1/C2-2 (2026-12-07): calls to an unreachable capability are refused; only the prober heals it.

## 2. Decisions (binding: the approved decision log)

Row numbers are the decision log's.

| # | Decision | Section |
|---|----------|---------|
| 0 | **Scope.** G6c = operator-visible capability health and a circuit breaker on the tool listing. Out: telling the model, metrics export, mTLS, per-source exchange limiter, admission policy (all remain risks). | 1, 19 |
| 1 | **Where health lives.** Table `capability_health` (migration 0032; `name` PK -> `capability_manifest` `ON DELETE CASCADE`; `status`, `consecutive_failures`, `last_ok_at`, `last_checked_at`, `last_error` <= 256, `updated_at`). Writes are idempotent upserts (two replicas would only double the probes; single replica stays the invariant). On coordinator start the in-memory state is LOADED from the table: hysteresis survives restarts. | 4, 13 |
| 2 | **Signals and probe identity.** (a) Background prober: tick 30 s +-20 % jitter, concurrency <= 8, per-capability timeout 5 s, re-reads the manifest list every tick (never upserts a deleted name). Probe = MCP `initialize` + `tools/list` ONLY (never `tools/call`), carrying an identity token with `sub` = the reserved string `kubeclaw-probe` (not a valid principal id, so no real principal can hold it), `channel_instance` = `conversation_ref` = `kubeclaw-probe`, `aud` = the capability name, plus a new claim `purpose: "probe"`. Works for legacy capabilities (no service principal needed). (b) Opportunistic signals from real per-turn listings, `/mcp` listings and tool calls count ONLY transport-level failures (connect_refused, timeout, tls, HTTP 5xx, invalid MCP response) and any success; user-specific outcomes (401/403/other 4xx, MCP application errors) never advance the state machine. All writes (prober + opportunistic) go through one in-process throttle: write on a state change or when the row is >= 60 s stale. | 7, 8, 9, 10 |
| 3 | **States and hysteresis.** `unknown` -> `healthy` on first success; `healthy` -> `degraded` after 1 failure; `degraded` -> `unreachable` after 3 consecutive failures; any success -> `healthy` (`consecutive_failures = 0`). | 6 |
| 4 | **Circuit breaker.** BOTH the per-turn listing (`turn/tools.rs`) and the gateway `/mcp` `tools/list` path skip capabilities whose status is `unreachable`; `unknown`/`degraded` are dialled. A recovered capability returns on the next successful probe (<= ~36 s, documented; no half-open dial from the turn path). Existing e2e tests that scale a capability down are listed and adapted (section 15.4). | 11 |
| 5 | **Calls and hooks.** `/mcp` callee calls, turn tool calls and hooks are NOT gated (they fail fast with existing timeouts and unchanged error paths) but their transport-level failures and successes feed the state machine (row 2b). G5b capability-reported tasks and `notifications/cancelled` are unaffected (probes never call tools). | 9 *(Note: superseded by tool-exec C2-1/C2-2 (2026-12-07): calls to an unreachable capability are refused; only the prober heals it.)* |
| 6 | **Admin exposure.** `GET /admin/registry/capabilities` and `/:name` include a `health` object `{status, consecutive_failures, last_ok_at, last_checked_at, last_error}`; `kubeclaw-admin registry list capability` shows a status column; `registry get capability --name` shows the object. No new grant (`admin:capabilities` read already covers it). | 12 |
| 7 | **`last_error` content.** Built ONLY from the error class + HTTP status code (`timeout`, `http_503`, `connect_refused`, `tls`, `invalid_response`, ...) — never reqwest `Display` output (may contain the endpoint URL with userinfo/query tokens), response bodies or headers. | 5, 14 |
| 8 | **Registration.** `PUT` unchanged (offline-tolerant, R216). Any manifest change (including endpoint or workload-only changes) resets health to `unknown`; the prober checks it next tick. | 13 |
| 9 | **Tests.** Unit, integration and e2e. | 15 |
| 10 | **Docs.** INSTALL, author guide, PROJECT-STATE risks, roadmap row. | 17 |
| 11 | **Network.** A capability in another namespace is probed over the same path as calls, so a blocked NetworkPolicy correctly shows as `unreachable` (documented). | 14, 17 |

Round-2 clarifications (binding, folded in where they apply):

| # | Clarification | Where |
|---|---------------|-------|
| (a) | `HttpMcpClient` gains a typed transport-error classification and an explicit HTTP status check in its request path; `last_error` is built from the class only; a unit test per class. | 5 |
| (b) | A probe answered with an HTTP 4xx counts as REACHABLE (healthy for breaker purposes) with `last_error` recorded (e.g. `http_401`). Documented: capabilities must accept tokens with `purpose=probe`. | 6.3, 8, 17 |
| (c) | Opportunistic transport failures from turns count toward the 3 consecutive failures (a dead capability is hidden after ~3 failed turns or ~90 s of probes, whichever first). | 6, 9 |
| (d) | The probe token is minted with the coordinator keyring like `listing_identity`; TTL = probe timeout + 5 s; `purpose` is an `Option` claim (`serde(default)`, skipped when `None`) so older verifiers ignore it; no G1 claims on probe tokens. | 8 |

Details the decision log left open, each marked **(spec decision)** where it appears:

| # | Spec decision |
|---|---------------|
| SD1 | The request path of `HttpMcpClient` is the private `send_with_id` (`capability/mcp.rs:161`); the log's "`post()`" means it. The typed error is `CapabilityError { class, status }` implementing `std::error::Error` with the SAME `Display` text as today's messages (logs and the model-visible `capability tool X failed: {e}` text do not change), attached with `anyhow::Error::new` and read back by `downcast_ref`. `last_error` never uses `Display`. |
| SD2 | Classes and which advance the machine: see the table in section 5.2. 3xx and other non-2xx/non-4xx/non-5xx statuses are `invalid_response` (a redirect is never followed, `redirect::Policy::none()`; the endpoint is misconfigured). An error that carries no `CapabilityError` (a fake, or a future client) is UNCLASSIFIED: ignored by opportunistic callers, a failure of class `error` for the prober. |
| SD3 | A `tools/call` or hook that returns `Ok(_)` — including `isError: true` — is a SUCCESS signal (a response proves the server is up). *(Note: superseded by tool-exec C2-1/C2-2 (2026-12-07): calls to an unreachable capability are refused; only the prober heals it.)* |
| SD4 | One shared handle `CapabilityHealth` (`Arc`), in-memory authoritative for the breaker (a `std::sync::Mutex<HashMap>`, no DB read per turn), DB for admin/restart. `CapabilityHealth::disabled()` (records nothing, breaker never opens) is the default in `GatewayState::try_new` and in test constructors, so existing tests keep their behaviour; only the coordinator binary wires the live one. `TurnDeps` and `AdminState` gain a field; `visible_tool_list` gains a parameter (about 14 call sites and 18 `TurnDeps` constructors in tests change mechanically). |
| SD5 | Observations carry the entry's `epoch` read before the dial; a reset bumps it, and an observation with a stale epoch is dropped. This closes the "in-flight probe of the OLD endpoint reports after a re-PUT" race inside the process. |
| SD6 | The in-flight spawned DB write ordering guard: the upsert has `WHERE capability_health.updated_at <= EXCLUDED.updated_at`, `updated_at` being the observation's wall time, so two spawned writes cannot land out of order. |
| SD7 | Configuration is constants plus a `ProbeConfig` struct with `Default` (tests pass short values). No environment variable, no Helm value (section 16). |
| SD8 | `kubeclaw-admin registry list capability` prints a tab-separated table by default (a change from pretty JSON for that kind only; `list tool` and `list channel` and every `get` stay JSON, and the only existing CLI list test is `list tool`, `tests/admin_cli.rs:489`). |
| SD9 | A skipped (breaker-open) capability is not minted an identity token either: the check precedes the mint in the turn path. |
| SD10 | `notify_task_ended` (`task/sweep.rs:105`) is NOT a signal source: it is best-effort bookkeeping on a different cadence; excluding it keeps the list of sources to the five in section 9.1. |
| SD11 | Restart load tolerates a missing/garbled row (unknown status string cannot occur: CHECK constraint) and a row for a name no longer in the manifest list cannot exist (cascade). First tick runs 0-5 s after the listeners are up (random), not 30 s. |
| SD12 | A manifest re-PUT that changes nothing (the idempotent helm re-apply) does NOT reset health: the reset is keyed on a SQL row comparison inside the put transaction. |

## 3. User-visible behaviour

Operator, nothing to configure. After install:

```
$ kubeclaw-admin registry list capability --token "$T"
NAME        STATUS       FAILURES  LAST_OK               LAST_CHECKED          LAST_ERROR
echo        healthy      0         2026-10-08T14:02:11Z  2026-10-08T14:02:41Z  -
docs_index  unreachable  7         2026-10-08T13:58:03Z  2026-10-08T14:02:39Z  connect_refused
$ kubeclaw-admin registry get capability --name docs_index --token "$T"
{ "name": "docs_index", "endpoint": "...", ...,
  "health": { "status": "unreachable", "consecutive_failures": 7,
              "last_ok_at": "2026-10-08T13:58:03Z",
              "last_checked_at": "2026-10-08T14:02:39Z",
              "last_error": "connect_refused" } }
```

Behaviour over time for one capability:

1. Just registered: `unknown` (no row, or a row reset to `unknown`). It IS dialled by
   turns. The prober checks it within <= ~36 s (first tick: 0-5 s after start).
2. A success from any source -> `healthy`. A failure of a counting class -> `degraded`
   (still dialled). Three consecutive failures -> `unreachable`.
3. While `unreachable`, turns and `/mcp` `tools/list` skip it without dialling: its
   tools are absent (as today when it fails, but without the up-to-10 s stall and
   without the all-or-nothing budget overrun). Calls to it that are already in
   flight, hooks it declares and `/mcp` `tools/call` to it are NOT blocked and fail on
   their own timeouts exactly as before.
4. The prober keeps probing `unreachable` capabilities every tick. The first
   successful probe (or any successful call) flips it to `healthy`; the next turn
   lists its tools again. Recovery is therefore bounded by the tick: <= ~36 s after
   the capability accepts connections (plus the probe's own duration, <= 5 s).
5. A dead capability is hidden after ~3 failed turns or ~90 s of probes, whichever
   comes first (opportunistic failures count, clarification (c)).

> Note: superseded by tool-exec C2-1/C2-2 (2026-12-07): calls to an unreachable capability are refused; only the prober heals it.

Capability author: your server receives, every ~30 s, an `initialize` followed by a
`tools/list` with a bearer identity token whose `sub` is `kubeclaw-probe` and whose
`purpose` is `probe`. Both methods must be side-effect free, uncharged and cheap; you
must ACCEPT the token (a 4xx counts as reachable but is recorded as `last_error`).

## 4. Data model (migration `0032_capability_health.sql`)

Verified: the latest migration is `crates/store/migrations/0031_workload_identity.sql`;
the next number is **0032**. Nothing references `capability_manifest` today
(`grep REFERENCES capability_manifest` is empty), so the new FK is the first.

```sql
-- crates/store/migrations/0032_capability_health.sql
-- G6c capability health (docs/specs/2026-10-08-v2-capability-health.md section 4). One small table, one row per
-- capability at most; a missing row means `unknown`. Locking: CREATE TABLE only, no change to existing tables.
CREATE TABLE capability_health (
  name                 TEXT PRIMARY KEY REFERENCES capability_manifest (name) ON DELETE CASCADE,
  status               TEXT NOT NULL CHECK (status IN ('unknown', 'healthy', 'degraded', 'unreachable')),
  consecutive_failures INTEGER NOT NULL DEFAULT 0 CHECK (consecutive_failures >= 0),
  last_ok_at           TIMESTAMPTZ,
  last_checked_at      TIMESTAMPTZ,
  last_error           TEXT CHECK (last_error IS NULL OR (char_length(last_error) <= 256 AND last_error ~ '^[a-z0-9_]+$')),
  updated_at           TIMESTAMPTZ NOT NULL DEFAULT now()
);
```

The `last_error` regex is defense in depth for decision 7: only the fixed vocabulary of
section 5.2 can ever be stored. `TIMESTAMPTZ` follows 0029/0030.

Store functions in a new `crates/store/src/capability_health.rs` (`pub mod` in
`lib.rs`; the module list there is `ids, seed, text, attachment, audit, capability,
...`): `load_all(pool) -> Vec<HealthRow>`, `upsert(pool, &HealthRow)` (below),
`list_by_name(pool) -> HashMap<String, HealthRow>` (for admin; same as `load_all`
keyed), `delete(pool, name)`.

The upsert never errors on a concurrently deleted capability:

```sql
INSERT INTO capability_health (name, status, consecutive_failures, last_ok_at, last_checked_at, last_error, updated_at)
SELECT $1, $2, $3, $4, $5, $6, $7 WHERE EXISTS (SELECT 1 FROM capability_manifest WHERE name = $1)
ON CONFLICT (name) DO UPDATE SET status = EXCLUDED.status, consecutive_failures = EXCLUDED.consecutive_failures,
  last_ok_at = EXCLUDED.last_ok_at, last_checked_at = EXCLUDED.last_checked_at, last_error = EXCLUDED.last_error,
  updated_at = EXCLUDED.updated_at
WHERE capability_health.updated_at <= EXCLUDED.updated_at
```

A foreign-key violation (SQLSTATE `23503`) from a delete landing between the `EXISTS`
and the insert is caught, logged at `debug` and dropped. Any other DB error is logged at
`warn` and the in-memory state still stands (the breaker does not depend on the DB).

## 5. Typed transport-error classification in `HttpMcpClient` (clarification (a))

This is the main hidden cost of the feature: today the client returns untyped
`anyhow` strings that embed the endpoint (e.g. `calling capability at {endpoint}: {e}`,
`capability/mcp.rs:200`), and `send_with_id` NEVER inspects the HTTP status (only
`notify_task_ended` does, `mcp.rs:~474`): a 401, 403 or 503 surfaces as "not valid JSON"
or a JSON-RPC error string. It is its own task with its own tests.

### 5.1 The type

New in `capability/mod.rs` (re-exported): `pub enum ErrorClass` and
`pub struct CapabilityError { pub class: ErrorClass, pub status: Option<u16>, message: String }`
implementing `Display` (the `message`, SD1) and `std::error::Error`, with
`ErrorClass::code(status) -> String` producing the stored/served token (5.2) and
`ErrorClass::advances() -> bool`. A helper
`pub fn classify(e: &anyhow::Error) -> Option<(ErrorClass, Option<u16>)>` is
`e.downcast_ref::<CapabilityError>()`.

### 5.2 Classes

| Class | `last_error` code | Cause in `HttpMcpClient` | Advances the machine (opportunistic) | Probe outcome |
|-------|-------------------|--------------------------|--------------------------------------|---------------|
| `ConnectRefused` | `connect_refused` | reqwest `is_connect()` and an `io::ErrorKind::ConnectionRefused` in the `source()` chain | yes | failure |
| `Dns` | `dns` | `is_connect()` and the chain carries the connector's "dns error" | yes | failure |
| `Timeout` | `timeout` | `is_timeout()` on send or on a body read (the 30 s client timeout), and the prober's own 5 s timeout | yes | failure |
| `Tls` | `tls` | `is_connect()`/request error whose chain carries a `rustls::Error` (the coordinator already depends on `rustls`) | yes | failure |
| `Connection` | `connection` | any other send/body-read transport error (reset, broken pipe, other connect error) | yes | failure |
| `Http5xx` | `http_<status>` (e.g. `http_503`) | response status 500-599 | yes | failure |
| `InvalidResponse` | `invalid_response`, or `http_<status>` for a 1xx/3xx | 2xx whose body is oversize (`MAX_RESPONSE_BYTES`), not UTF-8, not JSON, an SSE stream with no response, a missing `result`/`error`, or `tools/list` without a `tools` array or a tool without `name`; also any 1xx/3xx status | yes | failure |
| `Http4xx` | `http_<status>` (e.g. `http_401`) | response status 400-499 | NO | REACHABLE (healthy), `last_error` recorded |
| `McpError` | `mcp_error` | HTTP 2xx whose envelope has an `error` member | NO | REACHABLE (healthy), `last_error` recorded |

Everything except the last two is "transport-level" in the sense of decision 2b. An
unclassified error is SD2.

### 5.3 Where the status check goes and in what order

In `send_with_id`, right after `req.send()` returns (a send error is classified by the
table), `let status = resp.status();` is checked BEFORE the body is parsed:

* 5xx: the body is not read; return `Http5xx` with a `Display` of
  `capability at {endpoint} answered HTTP {status}` (logs only).
* 4xx: the (size-bounded) body is read; if it decodes to a JSON-RPC envelope with an
  `error`, the existing "returned a JSON-RPC error: {message}" `Display` is kept so a
  capability's own error text still reaches the model unchanged; either way the class is
  `Http4xx` with the status.
* 1xx/3xx: `InvalidResponse` with the status.
* 2xx: the existing path; its failures map to the classes above. A 2xx JSON-RPC `error`
  is `McpError`.

`notify_task_ended` already checks status; it is wrapped in the same type for
consistency but is not a signal source (SD10). The `CancelNotifier` is untouched.

The typed error is also produced by `list_tools` for "missing a `tools` array" and
"missing `name`" (`InvalidResponse`).

## 6. The state machine (`capability/health.rs`)

### 6.1 State

Per capability, in memory: `status`, `consecutive_failures: u32` (saturating at
1 000 000 (spec decision), the column is `INTEGER`), `last_ok_at`, `last_checked_at`,
`last_error: Option<String>` (a code from 5.2), `epoch: u64` (SD5) and the throttle
bookkeeping `last_persisted: {at, status, failures_bucket}` (section 10).

### 6.2 Inputs

`Observation = Success | Reachable(code) | Failure(class, status)`, built from a call
outcome by one pure function `observe(&anyhow::Result<T>, Source) -> Option<Observation>`:

| Outcome | Opportunistic source (turn, `/mcp`, hook, call) | Prober |
|---------|--------------------------------------------------|--------|
| `Ok(_)` (including `isError: true`, SD3) | `Success` | `Success` |
| classified, advancing class (a **call/hook** site: only `connect_refused`, `dns`, `tls`, `connection` — C4) | `Failure(class, status)` | `Failure(..)` |
| `timeout` / `http_5xx` / `invalid_response` from a **call/hook** site (C4) | `None` — argument-dependent | n/a (the prober never calls) |
| `Http4xx` / `McpError` | `None` — never recorded, never advances, never clears (user-specific) | `Reachable(code)` |
| unclassified | `None` | `Failure(Error)` (code `error`) |

### 6.3 Transitions (exact)

On `Success`: `status = healthy`, `consecutive_failures = 0`, `last_ok_at =
last_checked_at = now`, `last_error = None`.
On `Reachable(code)` (prober only): as `Success` except `last_error = Some(code)`
(clarification (b): a capability that rejects probe tokens shows `healthy` with
`last_error = http_401`, never a false `unknown`).
On `Failure(class, status)`: `consecutive_failures += 1`, `last_checked_at = now`,
`last_error = Some(code)`, and `status = unreachable` if `consecutive_failures >= 3`
else `degraded`. This holds from every prior status, including `unknown` (a never
healthy capability that fails 3 times is `unreachable`).

Hence: `healthy -> degraded` on the 1st failure, `degraded -> unreachable` on the 3rd
consecutive failure (so the 2nd failure leaves it `degraded`), and any success returns
to `healthy` from every status (a successful `tools/call` to an `unreachable`
capability heals it; calls are not gated, decision 5). Constants: `DEGRADED_AFTER = 1`,
`UNREACHABLE_AFTER = 3`.

> Note: superseded by tool-exec C2-1/C2-2 (2026-12-07): calls to an unreachable capability are refused; only the prober heals it.

State changes are logged once: `tracing::warn!(capability, from, to, last_error,
"capability health changed")` (`info` for a transition to `healthy`). Names and codes
only.

Time to hide a dead capability: failures arrive from probes at <= 36 s intervals and
from turns on every listing dial; three counting failures are reached by the third failing
probe: the first lands <= 36 s after the outage, the next two 24-36 s apart, each recorded up
to 5 s (the probe timeout) after its tick starts, i.e. roughly 50 s to 2 minutes, or sooner
through failing turns.

## 7. The prober (`capability/probe.rs`)

* **Spawn.** `run_capability_prober(pool, health, client, keyring, shutdown)` in the
  coordinator binary next to `tokio::spawn(run_scheduler(deps))`
  (`bin/kubeclaw-coordinator.rs:669`), using the same `Arc<dyn CapabilityClient>`
  (`HttpMcpClient::with_extra_roots`, line 518 — so the CA bundle and the redirect
  policy apply) and the same `KeyRing`. It stops on the shutdown signal.
* **Cadence.** Tick interval `PROBE_INTERVAL = 30 s`, each wait jittered uniformly in
  +-20 % (24-36 s). The first tick is a random 0-5 s after start (SD11). Ticks are
  scheduled from the tick START: a tick that overruns starts the next immediately.
* **Each tick.** Re-read `load_all_capability_manifests(pool)`
  (`store/src/capability.rs:30`) — the prober never caches the list, so a deleted name
  is never probed and never upserted, and a new or re-endpointed capability is picked up
  on the very next tick. Capabilities are probed with concurrency <= `PROBE_CONCURRENCY
  = 8` (`for_each_concurrent`), each under `tokio::time::timeout(PROBE_TIMEOUT = 5 s)`
  (an expiry is recorded as class `Timeout` by the prober itself).
* **Probe call.** `client.list_tools(&row.endpoint, &token)` — which is exactly
  `initialize` then `tools/list` — and NOTHING else. The prober has no code path to
  `call_tool`. A tool list that parses is `Success`; classification per 6.2.
* **Identity.** One probe token per capability per tick (section 8). A mint failure is
  logged and counted as a skipped probe (no observation).
* **Also probed:** capabilities that the breaker is hiding. That is how they recover.
* **Epoch.** The tick reads each entry's `epoch` before dialling and passes it with
  the observation (SD5).
* **Single replica.** Two coordinator replicas would each probe; upserts are idempotent
  and ordered by `updated_at`, so the cost is doubled probe traffic and nothing else.
  No lock (R229).

## 8. The probe identity token

`KeyRing` (`crates/broker/src/token.rs`) gets:

```rust
pub const PROBE_SUBJECT: &str = "kubeclaw-probe";
pub const PROBE_PURPOSE: &str = "probe";
pub fn mint_probe_identity(&self, audience: &str, ttl: Duration) -> anyhow::Result<String>
```

which signs the identity wire struct with `typ = TYP_IDENTITY`, `aud = audience`,
`sub = PROBE_SUBJECT`, `channel_instance = conversation_ref = PROBE_SUBJECT`,
`purpose = Some("probe")`, and none of `channel_verified`/`username`/`email`/`groups`
(clarification (d): no G1 claims; the claim-free `mint_identity` path, not
`mint_identity_with`). The shared private signer takes the `purpose` argument;
`mint_identity`/`mint_identity_with` pass `None`, so their wire bytes are unchanged.

* `IdentityTokenClaims` (`token.rs:130`) gains
  `#[serde(default, skip_serializing_if = "Option::is_none")] purpose: Option<String>`.
  The struct has no `deny_unknown_fields` (the test at `token.rs:~2160` pins that older
  verifiers ignore new members), so the claim is wire-compatible.
* `IdentityClaims` (the `verify_identity` result, `#[non_exhaustive]`) gains
  `pub purpose: Option<String>` so a capability or a test can read it.
* **TTL** = `PROBE_TIMEOUT + 5 s` = 10 s (clarification (d)); `aud` = the capability's
  name, as every identity token (cross-capability replay stays rejected).
* **Why `sub` cannot be a principal.** `PrincipalId` is a `uuid::Uuid`. The gateway
  parses delegation `sub` with `Uuid::parse_str` at `gateway/mcp.rs:296`,
  `gateway/tasks.rs:182`, `gateway/mod.rs:646`; and the gateway accepts delegation
  tokens only, not identity tokens. A probe token therefore (i) cannot name or act as a
  real principal, (ii) is not accepted by any gateway route, and (iii) if a capability
  tried to present it at the gateway it would fail closed at the parse. Legacy
  capabilities need no service principal (the common case); a workload capability's
  `svc:<name>` is never used or touched by probing.
* **Capability-side contract (author guide).** Verify as usual (`aud`, `typ`); accept
  `sub = kubeclaw-probe`; do not look up `sub` as a database id on `initialize`/`tools/list`;
  those two methods must be side-effect free, uncharged and cheap. The three reference
  capabilities (`capability-echo`, `capability-external`, `capability-summarise`) only
  verify `aud`/`typ` and log/echo `sub` (reviewed), so need no change; the integration
  test uses the real `verify_identity` to prove it.

## 9. Opportunistic signals

### 9.1 The exact list of call sites (verified at `0fdad60b`)

| # | Site | Call | Records |
|---|------|------|---------|
| 1 | `turn/tools.rs:424` (`visible_capability_tools`) | `capabilities.list_tools` in the `join_all` | per capability, as each future finishes |
| 2 | `turn/mod.rs:687` (the capability arm of tool dispatch) | `call_tool_with_meta` | `Ok(outcome)` / `Err(e)` |
| 3 | `turn/hooks.rs:185` (hook phase) | `call_tool` | `result` per capability (an `Ok` with `is_error` is a Success, SD3, though the hook itself is treated as failed) |
| 4 | `gateway/mcp.rs:370` (`tools_list`) | `list_tools` | per dial |
| 5 | `gateway/mcp.rs:539` (`tools_call` callee) | `call_tool` | `Ok` / `Err` |

Not sources: the prober (section 7, its own rules), `task/sweep.rs:105`
`notify_task_ended` (SD10), and `FakeCapability` (untyped errors are unclassified).
`HttpMcpClient` itself records nothing (it does not know the capability name; an
endpoint is not unique).

### 9.2 Budget overrun at site 1

The phase budget (10 s) can fire with listings still pending and then drops ALL
capability tools (unchanged). To attribute that to the right capability, each listing
future records its own outcome as it completes, and on a budget overrun the capabilities
that never completed are recorded as `Failure(Timeout)`. The budget behaviour itself is
not changed (SD of this spec: no per-capability early timeout is introduced).

### 9.3 The transport-only rule

`observe` (6.2) is the single place the rule lives. User-specific outcomes — 401, 403,
any other 4xx, an MCP application error — return `None` from every opportunistic
site: not recorded, not counted, and they do not even refresh `last_checked_at`. A
single user cannot hide a capability from everyone by provoking per-user rejections.
(Residual: a user who can make a capability's tool call time out can contribute
`timeout` failures; the prober's success heals within <= ~36 s, R228.)

## 10. Write throttle

All persistence goes through `CapabilityHealth::record`, which updates memory under the
lock and decides whether a DB write is due:

* write now if `status` changed, or `min(consecutive_failures, 3)` changed (so the
  first three failures persist; the saturated counter does not write per probe), or a
  reset happened;
* else write if the persisted row is >= `WRITE_REFRESH = 60 s` stale
  (`last_persisted.at`);
* else nothing.

Bound: <= 1 write per capability per 60 s in steady state, i.e. N writes/min for N
capabilities, regardless of how many turns list them. The write is a spawned task (the
turn path never awaits the DB for health); ordering is guarded by the upsert's
`updated_at` predicate (SD6). Admin `GET` therefore may lag memory by up to 60 s for
`last_ok_at`/`last_checked_at`; a status change is immediate (R228).

## 11. The circuit breaker

`CapabilityHealth::is_unreachable(name) -> bool` reads memory only. Both listing paths
consult it:

1. **Turn listing** — in `visible_capability_tools`, in the loop that authorizes and
   mints (`turn/tools.rs:~395`): after `authorize_capability` succeeds and BEFORE
   `listing_identity` is minted, `if health.is_unreachable(&row.name) { debug!(..); continue; }`
   (SD9). The skipped capability never enters `to_list`, so it is not dialled and does
   not consume the listing budget.
2. **Gateway `/mcp` `tools/list`** — in `gateway/mcp.rs:365`, before `identity_for` mints and `dials.push(..)` runs:
   the audited `admit_target` decision still runs (audit rows are unchanged), then the
   dial is skipped for an unreachable capability.

`unknown` and `degraded` are dialled. There is no half-open dial from the turn path:
recovery is the prober's job (<= ~36 s; documented, R227). A cold start is `unknown`
(or the loaded state, section 13) and is dialled — correct. `tools/call`, hooks and
every other path are not gated (decision 5).

> Note: superseded by tool-exec C2-1/C2-2 (2026-12-07): calls to an unreachable capability are refused; only the prober heals it.

## 12. Admin exposure

`registry_routes.rs`: `list_capabilities_route` (`:521`) and `get_capability_route`
(`:507`) currently return `Json<Vec<CapabilityManifest>>` / `Json<CapabilityManifest>`.
They return a wrapper

```rust
#[derive(Serialize)] struct CapabilityView { #[serde(flatten)] manifest: CapabilityManifest, health: HealthView }
```

so the manifest members are byte-for-byte as before and one `health` member is added:

```json
"health": {"status": "healthy", "consecutive_failures": 0,
           "last_ok_at": "2026-10-08T14:02:11Z", "last_checked_at": "2026-10-08T14:02:41Z",
           "last_error": null}
```

`HealthView` is read from the table (one query for the list, joined by name in
Rust); a capability with no row is `{"status":"unknown","consecutive_failures":0,
"last_ok_at":null,"last_checked_at":null,"last_error":null}`. Timestamps are RFC 3339 UTC.
Grant: the existing `admin:capabilities` check on both routes; no new grant, no new
route, no audit row (read). `PUT` is untouched (its response is unchanged).
Existing tests that compare a GET body for equality with the manifest
(`tests/admin_registry.rs`) must allow the extra `health` member.

CLI (`bin/kubeclaw-admin.rs`): `registry get` already prints the response as pretty
JSON (`render_manifest_json`, `:857`), so the `health` object shows without a code
change. `registry list capability` (SD8) prints a header and one tab-separated line per
capability, columns `NAME STATUS FAILURES LAST_OK LAST_CHECKED LAST_ERROR` (`-` for
null), through a new pure `render_capability_table(&Value) -> String` (unit tested like
`render_users`, `:846`). Other kinds keep `render_manifest_json`.

## 13. Registration, restart and deletion

* **Registration reset (decision 8, SD12).** In `put_capability_with_principal`
  (`store/src/registry.rs:505`), the transaction already reads the existing row; it
  gains a SQL row comparison (`(image, endpoint, credentials, hooks, uses,
  identity_claims, workload_namespace, workload_service_account) IS DISTINCT FROM (...)`)
  and, when the manifest changed, `DELETE FROM capability_health WHERE name = $1` in the
  same transaction (a missing row IS `unknown`, durable across a crash right after the
  commit). `PutOutcome::Updated` gains `manifest_changed: bool`
  (`PutOutcome::Created` implies a reset of any stale memory entry). After commit,
  `put_capability_route` calls `health.reset(name)` (state = `unknown`, `epoch += 1`,
  throttle bookkeeping cleared). The reset covers endpoint changes AND workload-only
  changes. `PUT` never probes and never blocks on reachability (R216).
  Residual: an in-flight write from before the reset may land between the commit and the
  in-memory reset; the next probe (<= ~36 s) corrects it (R228).
* **Restart (decision 1).** At startup, before the listeners serve, the binary calls
  `CapabilityHealth::load(pool)`, reading every row into memory (status, failures,
  timestamps, last_error). Hysteresis therefore survives a restart: an `unreachable`
  capability stays hidden from the first turn (the prober then re-checks it within
  seconds); a `degraded` one keeps its failure count. A cold coordinator with an empty
  table starts everything `unknown` (dialled once; harmless). Wall-clock
  `last_*_at` are restored as stored.
* **Deletion.** `ON DELETE CASCADE` removes the row when `delete_capability`
  (`store/src/registry.rs:732`) deletes the manifest. `delete_capability_route`
  (`registry_routes.rs:534`) also calls `health.forget(name)` after a successful
  delete (no stale memory entry, no breaker state surviving a re-registration). The
  prober re-reads the manifest list every tick, so it can neither probe nor upsert a
  deleted name; the upsert's `EXISTS` guard and FK-violation handling (section 4) cover
  the race inside a tick.
* **Seed path.** `kubeclaw-coordinator seed-fixture` writes `capability_manifest`
  rows from another process and does not reset health; a stale row for a reused name is
  corrected by the next probe (R230). E2E tests use unique capability names.

## 14. Security invariants

1. **No URL, body or header leakage.** `last_error` is generated from the closed
   vocabulary of 5.2 (class + status code only; `last_error ~ '^[a-z0-9_]+$'` in the
   DB). No `Display`/`Debug` of a reqwest error, no response body, no header, no
   endpoint ever reaches the table, the admin response, the CLI or `tracing` at the new
   state-change log line. (The pre-existing `warn!(error = ?e, endpoint = %row.endpoint)`
   lines for failed listings are unchanged; they are logs, not served.)
2. **Probes cannot act as a principal.** `sub = kubeclaw-probe` is not a UUID, so no
   `PrincipalId` can equal it, no policy/grant lookup can succeed for it, and the
   gateway fails closed on it (section 8). Probes carry no G1 claims and no delegation
   header, never call `tools/call` (the prober has no such code path), and so can
   neither start G5b tasks nor trigger `notifications/cancelled`.
3. **One user cannot hide a capability from everyone through user-specific
   outcomes** (9.3) **or through argument-dependent failures of their own calls**: a
   call/hook site records only failures before the capability answered (C4).
4. **The breaker only hides.** It never grants, never widens a decision; an
   `unreachable` capability's tools are omitted exactly as an erroring one's already
   were. Authorization audit rows are unchanged.
5. **Network.** The probe uses the same endpoint, client, CA bundle, redirect policy
   (`none`) and network path as calls. A NetworkPolicy/egress/DNS fault that blocks the
   coordinator therefore shows as `unreachable`, which is the truth for the breaker
   (decision 11).
6. **Cheap and bounded.** One `initialize` + `tools/list` per capability per ~30 s,
   5 s timeout, 8 concurrent, response bodies bounded by the existing 1 MiB cap.

## 15. Tests (three levels)

Each level has new tests; existing tests are updated where listed. Regression for the
defects this closes (silent drop, stall) are in 15.2/15.3.

### 15.1 Unit

* **State machine** (`capability/health.rs`): `unknown -> healthy` on first success;
  `healthy -> degraded` on 1 failure; `degraded -> degraded` on the 2nd;
  `-> unreachable` on the 3rd consecutive failure; `unknown` + 3 failures ->
  `unreachable`; a success between failures resets the counter; success from
  `unreachable` -> `healthy` with `consecutive_failures = 0`; counter saturates and does
  not overflow.
* **Source rules** (`observe`): `Failure` classes advance from an opportunistic
  source; `Http4xx`, `McpError` and an unclassified error return `None` from an
  opportunistic source and **never** change state or `last_checked_at`; **a probe that
  gets a 4xx is `Reachable`** (healthy, `last_error = http_401`); an unclassified error
  from the prober is `Failure(error)`; `Ok` with `isError: true` is a Success.
* **Write throttle:** a state change writes immediately; the same state within 60 s does
  not; at >= 60 s stale it does; failures 1, 2, 3 each write, 4..n do not; a reset
  writes; N rapid observations produce <= 1 write (using an injected clock).
* **Error classification, one test per class** (real local sockets/wiremock in
  `tests/capability_mcp.rs`, `tests/capability_tls.rs`): `connect_refused` (a bound-then-
  dropped port), `dns` (an unresolvable `.invalid` host), `timeout` (a server that
  accepts and stalls, short client timeout), `tls` (the plain-TCP listener answered to an
  `https` endpoint and the existing wrong-CA PKI of `capability_tls.rs`), `connection`
  (a server that resets mid-body), `http_503` (and `http_500`), `invalid_response`
  (HTTP 200 non-JSON; oversize; SSE with no response; `tools/list` without `tools`),
  `http_401`/`http_403`/`http_404` (`Http4xx`, **not advancing**), a 4xx with a JSON-RPC
  error body (`Http4xx`, message preserved), a 2xx JSON-RPC error (`mcp_error`), a 302
  (`invalid_response`, redirect not followed — extends
  `a_capability_redirect_is_not_followed_and_the_call_fails_cleanly`). Every case also
  asserts `code()` contains neither the endpoint host nor any body/header text, and
  that `Display` is unchanged from today's text.
* **Breaker selection** (pure function used by both paths): `unreachable` skipped;
  `unknown`, `degraded`, `healthy` kept; `disabled()` never skips.
* **`last_error` vocabulary:** every `code()` result matches `^[a-z0-9_]+$` and <= 256.
* **Probe token** (`broker/src/token.rs`): `mint_probe_identity` verifies with
  `verify_identity` for its `aud`; `sub == "kubeclaw-probe"`, `purpose == Some("probe")`,
  `channel_instance == conversation_ref == "kubeclaw-probe"`, no G1 claims; TTL is
  honoured; an OLD-verifier view (the `OldVerifierView` struct at `token.rs:~2150`)
  reads the same token; `mint_identity`/`mint_identity_with` tokens have no `purpose`
  member in their payload; `"kubeclaw-probe"` is not parseable as a `Uuid`.
* **CLI:** `render_capability_table` (header, columns, `-` for null, empty list).
* **Docs/wiring pins:** see 15.2 last bullets.

### 15.2 Integration (real Postgres via the existing `test_pool()`, in-process coordinator, wiremock MCP servers; new `tests/capability_health.rs`)

* **Fail / recover walk.** A wiremock capability that fails then recovers; with a short
  `ProbeConfig`, the prober drives `unknown -> healthy -> degraded -> unreachable -> healthy`
  and the table row matches each state (status, failures, `last_error` code).
* **A 4xx probe is reachable.** A capability that answers `initialize` with 401: row
  `healthy`, `last_error = http_401`, never `unknown`/`degraded`.
* **User-specific 4xx never advances.** Through the real turn listing, a capability
  answering 403 to the user's identity 10 times leaves the state `healthy` and
  `consecutive_failures = 0`; through the real `/mcp` listing and a `tools/call` too.
  Contrast: three 503s through the listing DO make it `unreachable` (clarification (c)).
* **Breaker skips unreachable in BOTH paths.** With the row/memory `unreachable`: the
  turn's `visible_tool_list` makes **zero** requests to the wiremock capability (request
  count asserted) and the turn completes in well under the old 10 s; the gateway `/mcp`
  `tools/list` makes zero requests to it but still writes its authorization audit row;
  a healthy sibling capability is still listed in both. `degraded` and `unknown` ARE
  dialled.
* **Budget no longer starved.** A black-holed capability that is `unreachable` no longer
  triggers the all-or-nothing budget drop: the sibling's tools are listed.
* **Probe identity.** The prober's request to the wiremock capability carries a bearer
  that `verify_identity(token, name)` accepts with `principal == "kubeclaw-probe"`,
  `purpose == Some("probe")`, `channel_instance == conversation_ref == "kubeclaw-probe"`,
  TTL <= 10 s; the recorded JSON-RPC methods are exactly `initialize` and `tools/list`
  (never `tools/call`); it works for a capability with no workload and no service
  principal; a capability without a keyring entry changes nothing else.
* **Admin GET.** `GET /admin/registry/capabilities` and `/:name` show `health` for a
  probed capability, the all-`unknown` object for one never probed, the manifest members
  unchanged; a user without `admin:capabilities` is still refused (no new grant).
* **PUT resets.** After `healthy`/`unreachable`, a `PUT` that changes the endpoint
  resets to `unknown` (row deleted, memory `unknown`, epoch bumped); a `PUT` that
  changes only `workload` resets too; an identical re-`PUT` does NOT reset; an in-flight
  observation with the old epoch is dropped.
* **Restart keeps state.** Build `CapabilityHealth::load` over a pool holding an
  `unreachable` row: `is_unreachable` is true before any tick and the first turn skips
  the capability; a `degraded` row keeps `consecutive_failures`.
* **Delete cascades.** Deleting the capability (route and store) removes the
  `capability_health` row; `forget` drops memory; the prober never upserts a deleted
  name (delete mid-tick: no error, no row).
* **last_error never leaks.** A capability at an endpoint with userinfo and a query
  token (`http://user:s3cret@127.0.0.1:PORT/mcp?token=abc`) that refuses connections:
  the row, the admin GET and the CLI output contain no `s3cret`, `abc`, host or port.
* **Write volume.** Many turns listing one healthy capability produce <= 1 row write per
  60 s (counted via `updated_at` changes with a paused clock).
* **Unchanged paths.** An unreachable capability's `tools/call` through `/mcp` still
  returns `capability call failed`; a hook against it still fails open; a successful
  `tools/call` heals an `unreachable` capability.
* **Wiring pins** (lesson of workspace tests masking startup panics): a source pin on
  `bin/kubeclaw-coordinator.rs` like `main_registers_the_task_tools_and_spawns_the_scheduler_loop`
  (`:2086`) asserting `CapabilityHealth::load`, the prober spawn, and the health handle
  passed to `TurnDeps`, `GatewayState` and `AdminState`; and **the binary boots** (the
  existing startup tests) with the prober running.
* **Docs pins** (`tests/docs_capability_health.rs`, like `docs_capability_credentials.rs`):
  the INSTALL and author-guide sections carry the literals (`kubeclaw-probe`,
  `purpose`, `unreachable`, `unknown`, `degraded`, `http_401`, `purpose=probe`, "side-effect
  free", the recovery bound), PROJECT-STATE carries risks 227-232, the roadmap says G6c
  health shipped and what moved on.

### 15.3 End to end (kind/minikube, new `e2e/tests/capability_health.rs`)

Its own namespace and its own capability name, so it never touches the shared
`capability-echo` Deployment (used under the literal name `echo` by `capability.rs`,
`attachments.rs`, `identity.rs`) or the `kubeclaw-e2e-ext` namespace of
`workload_identity.rs`/`capability_credentials.rs`. Setup: create namespace
`kubeclaw-e2e-health`, label it `kubeclaw.io/capability-namespace=true`, apply
`e2e/manifests/capability-external.yaml` with `kubeclaw-e2e-ext` replaced by the new
namespace and `KUBECLAW_CAPABILITY_NAME` `"external"` replaced by `"health-external"`
(the vehicle pins `aud` to that env), apply the reference NetworkPolicy as
`workload_identity.rs::ext_ready` does, register the capability `health-external`
(legacy, no `workload`) through `kubeclaw-admin registry put`, and seed a channel
whose user holds `capability:health-external` (`seed_e2e_fixture_with_capability_and`).
Cases (one `#[test]` each, serialized by a file-local mutex):

1. `healthy_within_two_ticks`: `registry get capability` shows `health.status ==
   "healthy"` within 90 s of registration.
2. `scaled_to_zero_becomes_unreachable_and_turns_stay_fast`: `kubectl scale
   deployment/capability-external --replicas=0`; poll the admin GET until `status ==
   "unreachable"` within 180 s (3 failures at ~30 s plus slack); assert `last_error` is
   one of `connect_refused`, `timeout`, `connection` and contains neither the namespace
   nor `svc.cluster.local`; then a turn through the channel completes in **< 8 s**
   (below the 10 s listing budget; the capability is not dialled) and the capability's
   tool is not offered.
3. `scaled_back_becomes_healthy_and_tools_return`: scale to 1, `rollout status`, poll
   until `healthy` within 90 s (<= ~36 s tick + start-up), then a turn calling
   `health-external__<tool>` succeeds end to end.
4. `teardown`: delete the capability registration and the namespace (named `zz_`
   so it runs last, like `zz_teardown_deletes_the_capability_namespace`).

Environment hygiene per `e2e-cluster-hygiene`: unique names so a leftover `unreachable`
row never hides a later run's capability (R230).

### 15.4 Existing tests that scale a capability down and need adapting

Searched `e2e/tests/` for `scale`, `replicas`, delete-deployment and kill patterns:
**no existing e2e test scales a capability down** (the only `replicas` hit is the
rendered-chart assertion in `install_render.rs:176`), so none assumes a dial each
turn against a dead capability. The existing tests that exercise an unreachable or
erroring capability do so in-process with `FakeCapability::unreachable()`
(`capability/fake.rs:45`), whose untyped error is UNCLASSIFIED (SD2) and so never moves
the state machine: `tests/capability_tools.rs::an_unreachable_capability_is_omitted_and_the_turn_continues`
(`:192`) and the other `tests/*.rs` that construct it keep passing unchanged. The tests
that DO need mechanical edits:

* every `TurnDeps { .. }` constructor (18 files, listed by `grep -rn "TurnDeps {"`;
  `tests/capability_hooks.rs:170`, `read_message.rs:198`, `delegation_delivery.rs:231`,
  `admin_channel_instances.rs:228`, `turn/mod.rs:2295`, ...) gains
  `health: CapabilityHealth::disabled()`, and every `visible_tool_list(..)` caller
  (`anonymous.rs`, `background_tasks_tools.rs`, `capability_tools.rs`, `origination.rs`,
  `read_message.rs`, `schedule_lifecycle.rs`, `turn/mod.rs`) the new parameter;
* `tests/admin_registry.rs` GET assertions tolerate `health`;
* `e2e/tests/support/mod.rs` capability fixtures are unchanged.
* `FakeCapability` gains `failing_with(ErrorClass, Option<u16>)` and
  `set_list_error(..)` so integration tests can inject CLASSIFIED errors.

### 15.5 Mutation checks (atomic mutate/test/restore, `touch` after restore)

Each must turn at least one named test red: remove the `unreachable` check in the turn
path; remove it in the `/mcp` path; make `observe` advance on `Http4xx`; make the prober
treat a 4xx as a failure; build `last_error` from `Display`; drop the `EXISTS` guard in
the upsert; skip the reset in the PUT transaction; skip `load` at startup; drop the
`purpose` claim; make the probe call `tools/call`.

## 16. Configuration

Constants (spec decision, SD7); no environment variable and no Helm value in this
spec. They are fields of `ProbeConfig` with `Default` so tests can shorten them:

| Constant | Value | Notes |
|----------|-------|-------|
| `PROBE_INTERVAL` | 30 s | each wait jittered +-20 % (24-36 s) |
| `PROBE_JITTER` | 0.2 | fraction |
| `FIRST_TICK_DELAY` | uniform 0-5 s | (spec decision) |
| `PROBE_CONCURRENCY` | 8 | |
| `PROBE_TIMEOUT` | 5 s | per capability |
| `PROBE_TOKEN_TTL` | `PROBE_TIMEOUT + 5 s` = 10 s | clarification (d) |
| `DEGRADED_AFTER` / `UNREACHABLE_AFTER` | 1 / 3 consecutive failures | |
| `WRITE_REFRESH` | 60 s | |
| failure-counter saturation | 1 000 000 | (spec decision) |

An operator knob (disable the prober, tune the tick) is deferred until someone needs it:
adding an environment variable later is compatible.

## 17. Documentation

* `docs/INSTALL.md`, new subsection under "Operating externally-deployed capabilities
  (G6a)" (`:1035`): the four states and the transitions; how to read `registry list
  capability` / `get`; the breaker (what an `unreachable` capability looks like to the
  model: its tools are absent) and the recovery bound (<= ~36 s); the probe cadence
  (constants, no env); that a blocked NetworkPolicy shows as `unreachable`; the
  troubleshooting rows for `last_error` codes (`connect_refused`, `dns`, `timeout`, `tls`,
  `http_5xx`, `http_401` = "your capability rejects probe tokens"); an upgrade note
  (migration 0032, no operator action).
* `docs/capability-author-guide.md`, new subsection after "Verify the coordinator's
  calls" in 5h: probes are `initialize` + `tools/list` with `sub = kubeclaw-probe` and
  `purpose = probe`; those methods must be side-effect free, uncharged and cheap; accept
  the token (a 4xx counts as reachable but is recorded); do not look the `sub` up as a
  principal; return a 5xx only when you are genuinely unavailable.
* `docs/PROJECT-STATE.md`: a G6c row in the milestone table, risks 227-232 (section 18),
  and the "G6c is next" note updated to name what remains (mTLS, ingress policy,
  admission variant).
* `docs/plans/2026-10-04-v2-interface-gaps-roadmap.md`: the G6c row (`:41`) split
  into "health/readiness (done)" and the remainder.

## 18. Accepted risks (continue PROJECT-STATE numbering; highest today is 226, verified)

* **R227. Recovery is prober-bound, up to ~36 s (plus the probe's duration).** There is
  no half-open dial from the turn path; an `unreachable` capability's tools are absent
  for up to one tick after it is back. Accepted for simplicity and bounded turn cost.
* **R228. Admin health can lag memory by up to 60 s, and a few races self-correct on
  the next probe.** `last_ok_at`/`last_checked_at` persist at most once a minute (a
  status change is immediate); an in-flight write straddling a re-`PUT` reset can land
  after it. (A user's tool arguments cannot hide a capability: call/hook sites ignore
  timeouts, 5xx and invalid bodies, C4; the cost is that a capability whose calls
  always hang while its `tools/list` answers is only detected by the prober, which
  does answer.) No data loss, no privilege effect.
* **R229. The prober assumes a single coordinator replica.** Two replicas would each
  probe and write (idempotent, `updated_at`-ordered); no lock, no leader election.
* **R230. Probing has side effects on the capability and the seed path can leave stale
  health.** A capability that charges or logs per `initialize` pays one per ~30 s (the
  author guide says to keep them free); `seed-fixture` upserts manifests without
  resetting health, so a reused name can show stale state until the next probe.
* **R231. "Reachable" is not "usable".** A probe 4xx counts as reachable and the
  probe identity is not a real principal, so a capability that rejects every real user
  but accepts probes shows `healthy`; one that answers 5xx only to probe tokens is
  hidden although it would serve users. The admin `last_error` is the only hint.
* **R232. Health is coordinator-local and unauthenticated by the capability.** The
  state is derived from the coordinator's own view; there is no readiness endpoint
  contract with the capability and no metrics export (a future task), so an operator
  needs the admin API or logs to see it.

Risks 212, 214 and 215 stay open and deferred.

## 19. Out of scope

Telling the model about health; metrics/alerting export; mTLS (R212); a broker ingress
policy and a per-source exchange limiter (R214); a reference admission policy (R215);
a `PUT`-time reachability warning; gating `tools/call`, hooks or tasks on health; a
half-open dial; a readiness endpoint contract for capabilities; an operator knob for
the cadence; health for tool Jobs, channels or the broker; changing the 10 s listing
budget or introducing per-capability listing timeouts.

## 20. Open questions

None. Every point the approved decision log left open is a marked **(spec decision)**
above (SD1-SD12 and the two marked constants in section 16).

## Appendix A. Code references verified (`v2` @ `0fdad60b`, read-only)

* `turn/tools.rs`: `CAPABILITY_LISTING_BUDGET` (10 s, `:361`), `listing_identity`
  (`:~335`, `mint_identity` with the turn principal), `visible_capability_tools`
  (authorize + mint loop `:~395`, `join_all` + budget `:~424`, `Err` arm warn `:~459`),
  `visible_tool_list` (public; threads `capabilities`, `keyring`, ttl).
* `gateway/mcp.rs`: `tools_list` (`admit_target` per capability, `dials.push` `:365`,
  `join_all` `:370`, warn-and-skip `:~385`); `tools_call` callee (`:539`, generic
  `"capability call failed"`); `Uuid::parse_str(&claims.sub)` at `:296`
  (`tasks.rs:182`, `gateway/mod.rs:646`).
* `turn/mod.rs:~687` (`call_tool_with_meta` in the capability arm; error text
  `capability tool {name} failed: {e}`); `turn/hooks.rs:185` (`call_tool` in the
  `join_all`, fail-open warn).
* `capability/mod.rs`: `CapabilityClient` trait (`list_tools`, `call_tool`,
  `call_tool_with_meta`, `notify_task_ended`), `CAPABILITY_CALL_TIMEOUT` (30 s, `:24`).
  `capability/mcp.rs`: `HttpMcpClient` (`with_extra_roots`, `redirect::Policy::none()`),
  `send_with_id` (no status check; send error `anyhow!("calling capability at
  {endpoint}: {e}")`; `MAX_RESPONSE_BYTES`; JSON-RPC `error` bail), `list_tools`
  (`initialize` then `tools/list`), `notify_task_ended` (the only status check).
  `capability/fake.rs:45` `FakeCapability::unreachable`.
* `broker/src/token.rs`: `IdentityTokenClaims` (`:130`, no `deny_unknown_fields`),
  `mint_identity` / `mint_identity_with` (`:608`), `verify_identity` (`:~405`),
  the `OldVerifierView` test (`:~2150`). `PrincipalId` is a `Uuid`.
* `store`: latest migration `0031_workload_identity.sql` (next = **0032**);
  `capability::load_all_capability_manifests` (`:30`); `registry::put_capability_with_principal`
  (`:505`; `PutOutcome::{Created, Updated{..}}` `:315`); `registry::delete_capability`
  (`:732`); no existing FK to `capability_manifest`.
* `admin/registry_routes.rs`: `get_capability_route` `:507`, `list_capabilities_route`
  `:521`, `delete_capability_route` `:534`, `put_capability_route` `:428`; grant
  `admin:capabilities`. `AdminState` (`admin/mod.rs:184`); `GatewayState::try_new`
  (`gateway/mod.rs:407`, `with_capabilities`, `with_catalog`).
* `bin/kubeclaw-coordinator.rs`: `HttpMcpClient::with_extra_roots` `:518`, `TurnDeps`
  literal `:589`, `GatewayState` `:~610`, `run_scheduler` spawn `:669`, `AdminState::new`
  `:~690`, source-pin test `:~2086`. `bin/kubeclaw-admin.rs`: `render_manifest_json`
  `:857`, `RegistryAction::{Get, List}` `:~1304`/`:~1324`, `render_users` `:846`.
* e2e: `e2e/manifests/capability-external.yaml` (namespace `kubeclaw-e2e-ext`,
  Deployment/Service `capability-external`, env `KUBECLAW_CAPABILITY_NAME=external`);
  `workload_identity.rs::ext_ready` (namespace + label + reference NetworkPolicy +
  rollout); no e2e test scales a capability; the `echo` capability is shared.
* `docs/PROJECT-STATE.md`: risks run to 226 (G6b); `docs/INSTALL.md` has "Operating
  externally-deployed capabilities (G6a)" at `:1035`.

## Corrections from review (2026-10-08; binding over earlier sections)

- C1 `kubeclaw-admin registry list capability` stays JSON like every other kind; each entry carries a `health` object (`status`, `consecutive_failures`, `last_ok_at`, `last_checked_at`, `last_error`). No TSV table.
- C2 Write ordering uses a sequence, not a timestamp (pre-flight review M3; supersedes SD6's `updated_at` predicate and the `updated_at`-ordering mentions in sections 4, 9.3 and 14). `capability_health` gains `seq BIGINT NOT NULL DEFAULT 0` and the upsert's guard is `WHERE capability_health.seq <= EXCLUDED.seq`. `seq` is a strictly increasing per-process counter assigned under the entry lock (so seq order is state order), seeded from the table's `max(seq)` on `load` so a restart never issues a number the table refuses. `updated_at` remains the observation's wall time for display and the 60 s refresh throttle and is never an ordering key (it can tie after microsecond truncation). Two replicas have independent counters, so their writes are not ordered against each other (the single-replica invariant stands).
- C3 Epochs are globally monotonic (pre-flight review I4; refines SD5). `reset` takes the next value of a handle-wide counter instead of `current + 1`, so `forget` followed by `reset` (delete then re-register) can never reissue an epoch that an in-flight observation of the old registration still carries.
- C4 Call and hook sites count only pre-response failures (final review; supersedes the "transport-level failures" wording of decision 2(b), clarification (c) and section 9 for sites 2, 3 and 5). A `tools/call` or hook request carries user-chosen arguments, so a `timeout`, `http_5xx` or `invalid_response` from it can be the arguments' doing and must not let one user hide a capability from everyone. `observe` takes a three-valued `Source` (`Listing`, `Call`, `Probe`): from `Call`, only `connect_refused`, `dns`, `tls` and `connection` (the capability could not be dialled) advance; every other failure is ignored (recorded nowhere); a success still heals. Listing sites (1, 4) and the prober keep the full advancing set (their requests carry no user input). To make "before the capability answered" exact, a connection failure while READING a body whose status line already arrived is classified `invalid_response`, never `connection`.
