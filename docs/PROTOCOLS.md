# Protocols

The wire contracts between `kubeclaw-core` and every channel or capability
image live under [`proto/`](../proto). They are generated with `buf`
(`npm run proto:gen`), checked into `src/gen/` and committed — CI fails if
`npm run proto:check` produces a diff, so `src/gen/` is always exactly what
`proto/` compiles to.

## 1. The four packages

| Package | Path | Transport | Consumed by |
|---|---|---|---|
| `kubeclaw.channel.v1` | `proto/kubeclaw/channel/v1/` | Redis streams and pub/sub, proto3 JSON field bags | Every channel pod ↔ the orchestrator. Implemented orchestrator-side by `src/ipc/validate.ts` and `src/k8s/ipc-redis.ts`. |
| `kubeclaw.capability.v1` | `proto/kubeclaw/capability/v1/` | Connect (gRPC, or plain HTTP/JSON against the same route) | Every `kind: service` capability image ↔ the channel pod's preprocessor chain (`service-preprocessor.ts`/`service-client.ts`, in the channel-template host) and `src/capabilities/builders/service.ts` (orchestrator-side). |
| `kubeclaw.manifest.v1` | `proto/kubeclaw/manifest/v1/` | n/a — shared shape definition | The channel manifest (type, image, `jidPrefix`, `httpPort`, `sidecar`, `capabilities` flags) and the capability spec, mirroring `src/channel-manifests/reconciler.ts` and `src/capabilities/types.ts`. |
| `kubeclaw.credential.v1` | `proto/kubeclaw/credential/v1/` | n/a — shared shape definition | Credential-broker config: mappings and catalog entries. Written by the broker (kubeclaw-infra repo); parsed here by `src/credential-config.ts`, consumed by core's catalog and job runner. |

## 2. Wire encoding

- **`kubeclaw.channel.v1`** is proto3 JSON over Redis. Each Redis stream entry
  (`XADD`) is a flat bag of string fields; the message's `type` field selects
  which schema applies. Parsing is **strict** — `ignoreUnknownFields: false`
  — so an unrecognized field on an inbound message is a validation failure,
  not a silent drop. `src/ipc/validate.ts` runs this parse for every inbound
  stream the orchestrator reads; a message that fails validation increments
  `kubeclaw_ipc_rejected_total{stream}` and is rejected with
  `{ok:false,error:"invalid_request: <reason>"}` on the caller's result
  stream (`src/k8s/ipc-redis.ts`) instead of being processed.
- **`kubeclaw.capability.v1`** is a Connect service (gRPC, with plain HTTP/JSON
  as an equivalent transport — a capability can be exercised with `curl`).
  `Preprocess` carries an `attachments` field so a `transform`-effect service
  can read the raw bytes of a marker-referenced attachment (voice, image, PDF)
  without its own filesystem access; `augment`-effect services get the prompt
  only. `PostTurn` and `Health` complete the service contract.

## 3. Channel pod contract

A channel pod is one image, from any base. The orchestrator injects: channel
name and type, the Redis URL and channel-scoped credentials, the LLM base URL
(pointing at the credential broker), and the model. It mounts the groups,
store, and sessions PVCs and the specialists and tools ConfigMaps. The pod
must:

- publish `ready` or `error` on its status channel (`ChannelStatus` in
  `control.proto`),
- serve health and readiness endpoints,
- speak only the streams and messages defined in `kubeclaw.channel.v1` — the
  channel Redis ACL (`helm/kubeclaw/templates/redis.yaml`) permits only
  `xadd`/`xread`/`xrange`, pub/sub, `ping`, `reset`, `quit`, `info`; there is
  no `GET`/`SET`.

Channel images are gated by `orchestrator.channelImageAllowlist` /
`CHANNEL_IMAGE_ALLOWLIST` (glob patterns, same matcher as the tool-image
allowlist; empty permits any image). The pod builder (`src/k8s/channel-deploy.ts`)
has no init container, no runtime PVC, and no channel-source volume — every
channel pod is the whole host, from its own image.

A conformance suite (fixtures + a runner that drives a channel pod's Redis
streams and a capability's Connect RPCs against a fake orchestrator and fake
LLM) is delivered by a later sub-plan (sub-plan F of the repo-split). Until
then, satisfying this section plus the message shapes in `proto/` is the
contract a new channel or capability must meet.

## 4. v1 compatibility rule

Every `kubeclaw.channel.v1` message parses the fields `channel-runner.ts`
sends today, unchanged. A field that is a JSON-encoded string today (e.g. a
serialized `CapabilitySpec` or `string[]`) stays `string` in v1 and carries a
`// v1: JSON-encoded <shape>` comment in the `.proto` file rather than
becoming a typed/nested message. A field sent as the string `"true"`/`"false"`
stays `string`, not `bool`. Widening any of these to a typed field is a v2
decision, recorded as a comment in the proto source when it happens — v1
never changes shape under a consumer's feet.

## 5. Discovery reply

Group-capability discovery replies arrive on a per-request stream,
`kubeclaw:discovery:response:<requestId>` (`discovery.proto`,
`src/k8s/redis-client.ts`), not a plain string key — the channel Redis ACL
above has no `GET`, so a string-key reply was never reachable from a channel
pod's own permissions.

## 6. Consuming `proto/` from another language

There is no published Buf Schema Registry module yet. Until one exists, a
channel or capability written in a language other than TypeScript has two
options:

1. **Point `buf` directly at this git repository.** `buf generate` accepts a
   git reference as input (e.g.
   `buf generate "https://github.com/<org>/kubeclaw.git#subdir=proto"`) —
   no local checkout or BSR account required.
2. **Download the release tarball.** Tagging this repo `proto-v*` runs
   [`.github/workflows/release-proto.yml`](../.github/workflows/release-proto.yml),
   which attaches `kubeclaw-proto-<tag>.tgz` (the contents of `proto/`) to
   the GitHub release. Unpack it and point your language's protoc/buf
   toolchain at the result.

Publishing a generated npm package of `src/gen` is deferred until sub-plan C
(the channel template repo) needs it as a dependency — see the header comment
in `release-proto.yml`.
