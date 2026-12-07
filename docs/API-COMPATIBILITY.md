# KubeClaw API compatibility statement

This page says what a client of the coordinator's HTTP API may rely on. The reference is `docs/ADMIN-API.md`; the machine-readable
form is the OpenAPI document (`docs/openapi.json`, served by `GET /v1/openapi.json`). Each operation of the document carries
`x-kubeclaw-stability`: `stable` for every `/v1` operation, `may-change` for every `/admin` one.

## Before 0.1.0

There is no promise. `main` before the 0.1.0 tag changed freely, without aliases or deprecation periods (the API programme of
`docs/specs/2026-12-06-v2-api-consistency.md` renamed, retyped and removed routes, keys and codes). A client written against an
untagged commit is not covered.

## What is stable: `/v1/*` from the 0.1.0 tag

Within `/v1` the following do not change incompatibly:

- paths and methods;
- documented query parameters, request body fields and their meaning;
- documented response keys and their types (a key that is always present stays present, with the same type);
- error codes and the HTTP status of each code (one status per code), and `field` where the reference names one;
- stream event names and the keys of their payloads (the frames of the approvals, activity and run streams).

## What "additive" means, and what a client must tolerate

A minor release may add to `/v1`. A client must therefore:

- ignore response keys it does not know. The response schemas of the OpenAPI document are CLOSED IN THIS VERSION of the document
  (`additionalProperties: false` describes exactly what that server version emits): a code generator must not be configured to reject
  additions, and a client built from the document of one release must still tolerate the keys of the next;
- treat an unknown value of an enumeration generically: a new `status`, a new event name on a stream, a new `kind`, a new
  `reason`; for an event name that means ignoring the frame, for a status showing it as is;
- expect new error codes within a status class (a new `409` code beside the known ones: handle it as a `409`, and read `code` only
  for the cases it knows);
- expect new optional request parameters and body fields (they never become required);
- expect new keys in `features` of `GET /v1/session`, and read an absent key as "not supported".

The server in turn refuses unknown input (`400 unknown_parameter`, `400 unknown_field`), so a client must not send what the reference does not
document, and must not rely on a parameter that it has seen only in an OpenAPI document of a later version.

## What is not covered

- **`/admin/*`.** The operator surface may change between minor versions. Changes to `/admin` are listed under "API" in the CHANGELOG (the intention of the maintainers, not a guarantee that a test enforces).
- The `message` text of an error (read `code`, and `field`), and the order of keys in a JSON object or of frames that carry no ordering guarantee in the reference.
- Behaviour the reference does not document, including timing, and which of two valid errors a request with two faults gets.
- The test-only hooks (the `test-hooks` feature of the coordinator, the traffic validator and anything a test binary sets).
- The probes `/healthz`, `/readyz` and `/metrics` (their shape is stated in "Probes and metrics" of `docs/ADMIN-API.md` but they are for operators and orchestrators, not clients).
- The listeners of other protocols: the blob listener, the workload gateway and the channel gRPC service have their own contracts (`docs/channel-adapter-guide.md`).
- The human-readable output of `kubeclaw-admin` (tables and prose). The commands that print the API's answer as JSON follow the API they call, so that output is as stable as that API; the commands and flags themselves are not part of the API promise.

## Deprecation

A removal of, or an incompatible change to, a `/v1` route, parameter, key, code or event needs at least one minor release in which
the old form still works and is marked deprecated:

- in the reference (`docs/ADMIN-API.md`), with the release it was deprecated in and what replaces it;
- in the OpenAPI document (`deprecated: true`, with `"since 0.x: use ..."` as the description), on the operation, the parameter or the key;
- in the CHANGELOG, under "API".

The removal itself is listed under "API" in the CHANGELOG of the release that removes it. Nothing is deprecated in 0.1.0.

## How a client detects what a server supports

- `GET /v1/session` answers `version` (the coordinator's version) and `features` (the optional subsystems: the agent runs API, run events, activity,
  delegated access, the login methods). Read a feature before calling a route that depends on it; do not probe and read the `404`.
- `GET /v1/openapi.json` serves the OpenAPI 3.1 document of the running server. It lists every operation with its stability, its parameters, its
  schemas and the error codes it may answer. `kubeclaw-admin openapi` prints it.
