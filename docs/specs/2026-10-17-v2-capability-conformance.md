# v2 capability conformance suite (forgejo #109)

Status: approved by the maintainer in chat (2026-10-17: "Fix the remaining open issues"; design: a slim raw-HTTP suite
with no coordinator dependency, its own `/keys`, positive self-test, non-conforming stub, parity test with
`HttpMcpClient`). Branch `feat/capability-conformance` off `v2` @ `bf20066c`.

## 1. Problem

`conformance/` has `channel/` and `tool/` suites and nothing for capabilities. An out-of-tree capability author has no
way to prove interop with the coordinator's MCP client, which is how the `notifications/initialized` and SSE-decoding
gaps went unnoticed. The channel suite (`conformance/channel`, a fake coordinator with a reference self-test and a
deliberately non-conforming stub) is the precedent.

## 2. Deliverable

Crate `conformance/capability`, package `kubeclaw-conformance-capability` (workspace member, `version.workspace`,
path dependencies carry `version = "0.1.0"` like the channel suite because `scripts/tests/release_test.sh` checks it).
A `lib` plus:

- bin `kubeclaw-conformance-capability`: the suite;
- bin `nonconforming-any-token-stub`: a TEST FIXTURE, a minimal MCP server that accepts any bearer (its module doc says
  so), used to prove the auth checks are a real guard.

Dependencies: `kubeclaw-broker` (for `KeyRing` minting and `VerifyingKeyRing` JSON), `reqwest` (rustls, `json`,
`stream`), `tokio`, `axum` (the `/keys` server and the stub), `serde_json`, `anyhow`, `clap` if the workspace already
uses it (else hand-rolled args like the channel suite). **Not** `kubeclaw-coordinator` (dev-dependency only, for the
parity test).

## 3. How the suite runs

```
kubeclaw-conformance-capability --url <mcp endpoint> --audience <capability name>
    [--keys-bind 127.0.0.1:9100] [--signing-key-file <keyring.json>]
    [--tool <name> --arguments <json>] [--wait-secs 60]
```

- **Keys, default mode.** The suite generates a `KeyRing` (kid `conformance-1`), serves `GET /keys` on `--keys-bind`
  in the broker's exact shape (`{"verifying_keys":{"<kid>":"<b64url>"}}`, the same `VerifyingKeyRing` serialisation),
  prints `point the capability's KUBECLAW_BROKER_URL at http://<keys-bind>`, then polls `--url` (an `initialize` with a
  valid token) until it answers anything but a connection error, for at most `--wait-secs`.
- **Keys, `--signing-key-file` mode.** Loads an existing keyring (`KeyRing::load`) and does NOT serve `/keys`; for a
  capability already pointed at a real broker in a test environment. The rotation check is SKIP in this mode. The help
  text and the guide say: test environments only, never a production signing key.
- Output: one line per check, `PASS|FAIL|SKIP <id> <title>: <detail>`, then `N passed, M failed, K skipped`. Exit 0 iff
  no check FAILed.
- Library entry point: `pub async fn run_capability_suite(cfg: SuiteConfig) -> SuiteReport`, plus
  `pub async fn serve_keys(listener: tokio::net::TcpListener, ring: Arc<Mutex<KeyRing>>)` so tests can run in process.
  `pub const CHECKS: &[(&str, &str)]` lists every check id and title (the docs gate pins it).

## 4. The MCP driver

A small raw-HTTP driver in the lib (not `HttpMcpClient`), recording every request and response it makes so each check
can see exactly what happened:

- POST with `Content-Type: application/json`, `Accept: application/json, text/event-stream`, `Authorization: Bearer`.
- Response: JSON, or SSE decoded the way the coordinator does (guide §5i): match the response by JSON-RPC `id`; skip
  notifications, server-to-client requests and empty priming events; tolerate CRLF and multi-line `data:`.
- Echo `Mcp-Session-Id` when issued; never follow redirects (`redirect::Policy::none()`); 30 s timeout per request; a
  response body over 1 MiB (1048576 bytes) is a failure for that request.

## 5. Checks

Each check has an id, a guide section reference in its title, and is independent (a failure does not abort the run,
except C1: if initialize cannot succeed with a valid token, every later check is SKIP with reason "initialize failed").

| Id | Check | Pass when |
|---|---|---|
| C1 | initialize (§5i) | valid identity token → JSON-RPC result with `protocolVersion` and `capabilities`; records JSON vs SSE |
| C2 | notifications/initialized (§5i) | the notification gets any HTTP answer (2xx, or a refusal, which the coordinator tolerates); FAIL only on transport error/timeout or 5xx |
| C3 | tools/list (§5i) | `result.tools` is an array; `nextCursor` paging followed (max 50 pages); every `<audience>__<name>` matches `^[a-zA-Z0-9_-]{1,64}$`; every `inputSchema` is an object with `"type":"object"` |
| C4 | unknown tool (§5i, health §) | `tools/call` of `kubeclaw-conformance-no-such-tool` with request `_meta` → HTTP 200 with a JSON-RPC error or an `isError: true` result, never 5xx |
| C5 | named tool (§2) | with `--tool`: the call (with request `_meta` carrying `kubeclaw/turn_id`, `kubeclaw/tool_use_id`, `kubeclaw/max_response_bytes`) returns a result whose `content` is an array and `isError` is absent or boolean; SKIP without `--tool` |
| C6 | missing token (§5b) | initialize without `Authorization` → 401 |
| C7 | forged token (§5b) | a token signed by a key NOT in `/keys` (same kid string) → 401 |
| C8 | wrong audience (§5b) | a valid-signature identity token for another audience → 401 |
| C9 | expired token (§5b) | a valid-signature identity token whose `exp` has passed (mint with 1 s TTL, wait 2 s; the verifier allows no leeway) → 401 |
| C10 | wrong token type (§5b) | a non-identity token (`KeyRing::mint`, broker typ) signed by the trusted key → 401 |
| C11 | probe token (health §) | `mint_probe_identity(audience)`: initialize and tools/list → 200 |
| C12 | key rotation (§5b) | after `KeyRing::rotate("conformance-2")` (served `/keys` now has both kids), a token signed by the new key → 200 (the capability refreshes on an unknown kid); SKIP in `--signing-key-file` mode |
| C13 | session close (§5i) | if a session id was issued: `DELETE` with it → any of 200, 202, 204, 404, 405; FAIL on 5xx; SKIP if no session |
| C14 | no redirects (§5i) | no response in the run was a 3xx |

The response for C6-C10 must also not be a 2xx (the 401 requirement already implies it); the detail line names the
status seen.

## 6. Tests

**Unit** (lib): SSE decoding (by-id match, notification skip, server-request skip, empty priming event, CRLF,
multi-line data, id mismatch → error); qualified-name regex; check-report rendering and exit-code logic; C1 failure
→ the rest SKIP.

**Integration** (`conformance/capability/tests/`):
- `reference_capability.rs`: build and spawn `capability-echo` (pattern: `conformance/channel/tests/reference_adapter.rs`)
  with `KUBECLAW_BROKER_URL` at the suite's `/keys`, `KUBECLAW_CAPABILITY_NAME=echo`, `KUBECLAW_HTTP_BIND` on a free
  port; run the suite with `--tool echo --arguments '{"text":"hi"}'`: every check PASS except C13 (whatever echo does
  with sessions) — assert the exact expected PASS/SKIP set.
- `nonconforming_stub.rs`: spawn `nonconforming-any-token-stub`; the suite exits non-zero and C6, C7, C8, C9, C10 are
  FAIL while C1 and C3 PASS (proving the failures are the auth checks, not a broken stub).
- `cli.rs`: the built binary (honouring `KUBECLAW_CONFORMANCE_CMD`, like the channel suite) prints the summary line and
  the right exit code against the reference capability.
- `parity.rs`: the coordinator's `HttpMcpClient::list_tools` (dev-dependency) against the same `capability-echo`
  returns the same tool names as the suite's C3.

**e2e** (`e2e/tests/capability_conformance.rs`): port-forward the in-cluster `capability-echo`, write `shared_ring()` to
a temp keyring file, run the built suite binary with `--signing-key-file`, `--audience echo` and `--tool echo`, and
assert exit 0 with C12 SKIP and the rest as in the reference self-test. Calls `ensure_control_plane()`.

**Docs gate** (`e2e/tests/docs_capability_conformance.rs`): the guide's conformance section lists every id in `CHECKS`
(parsed from the lib source) and the CLI flags; the CHANGELOG bullet cites #109.

## 7. Docs

- `docs/capability-author-guide.md`: new section `## 5l. Conformance suite`: what it checks (the table, by id), how to
  run it in both key modes, the test-only warning on `--signing-key-file`, how to read the output. A pointer from §5i.
- `conformance/capability/README.md` is NOT added (the guide is the single source, as for the channel suite).
- `CHANGELOG.md` `[0.1.0]` Added bullet citing #109.

## 8. Out of scope

Hooks (`kubeclaw/on_*`) and task (`kubeclaw/task`) conformance; the workload gateway (`/v1/messages`, `/mcp` client
side of a capability); a docker image or release-script wiring for this suite (follow-up if wanted); load or timing
checks beyond the 30 s per-request timeout.

## 9. Done when

Workspace and e2e gates green (each run reviewed), merged to `v2`, pushed to forgejo, #109 closed with a comment
linking the guide section.
