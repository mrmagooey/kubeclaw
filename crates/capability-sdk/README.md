# kubeclaw-capability-sdk

SDK for KubeClaw capabilities (MCP servers the coordinator calls). It verifies the identity token the coordinator sends with
every call and types the hook arguments and results.

```toml
kubeclaw-capability-sdk = { git = "https://github.com/mrmagooey/kubeclaw.git", tag = "v0.1.0", features = ["fetch"] }
```

Use `rev = "<sha>"` until the v0.1.0 tag exists.

| Feature | Adds |
|---------|------|
| (none)  | `VerifyingKeyRing` (verification, JWKS), `IdentityClaims`, `GroupClaim`, `PrincipalClaims`, `bearer_token`, the typed `hooks` |
| `fetch` | `KeyClient`: fetches the broker's `/keys` (10 s timeout, 1 MiB cap) and refreshes on an unknown key id (single-flight, at most once per 5 s) |
| `gateway` | `TaskDelegation` (mints and refreshes the task delegation of a task, single-flight) and `AgentRuns` (start, wait for, list and cancel background agent runs under that task) and `Tasks` (get, extend, list and cancel the capability's own tasks) and `Notices` (send a notice to a user who switched notices on for the capability), with the typed `GatewayError`. Implies `fetch` |
| `mint`  | `KeyRing`, a signing key ring. Authors do not need this: only the broker signs tokens in production; the capability conformance harness and tests use it |

```rust
use std::time::Duration;
use kubeclaw_capability_sdk::{bearer_token, KeyClient};

# async fn handle(authorization: &str) -> anyhow::Result<()> {
// Use a client with timeouts: a hung broker must not hang the capability.
let http = reqwest::Client::builder()
    .connect_timeout(Duration::from_secs(5))
    .timeout(Duration::from_secs(30))
    .build()?;
let client = KeyClient::connect(http, "http://broker.kubeclaw.svc.cluster.local:8443").await; // once, at startup
let token = bearer_token(authorization).ok_or_else(|| anyhow::anyhow!("no bearer token"))?;
let claims = client.verify_with_refresh(token, "my-capability").await?;
println!("call is for principal {}", claims.principal);
# Ok(()) }
```

`KeyClient::verify_with_refresh` is STRICT: it accepts an ordinary tool call (a token with no `purpose`) and refuses probe,
lifecycle and task-event tokens. A capability that serves those hooks calls `verify_purpose_with_refresh(token, aud,
Purpose::Probe)` (or `Lifecycle`, `TaskEvent`) for them; `verify_any_purpose_with_refresh` accepts every purpose and is unsafe
for tool calls; it is for a body-fencing proxy (the auth-proxy) that cannot know the purpose at verify time. A refresh happens only for an unknown `kid`; failures are a
typed `#[non_exhaustive]` `VerifyError`. On the key ring itself, `verify_identity` accepts any `purpose`; fence the purposes with
`verify_call`, `verify_probe`, `verify_lifecycle` and `verify_task_event`. A TypeScript capability verifies the same tokens with a stock JOSE library against `/keys.jwks`
(capability author guide, section 5b).

`KeyClient::load` is `connect` for an instance you configured (`with_fetch_timeout`); hook results gain `HookMeta::drop_rich` and `Content::resource_link`.

The typed `hooks` are forward compatible: no type refuses an unknown field, every string enum has an `Unknown` variant that an
unrecognised value deserialises to, and enums and structs are `#[non_exhaustive]` (build results with `HookResult::text`,
`HookResult::veto`, `HookResult::default` and `Content::text`, then assign fields). The proto schemas remain the authority for what the
coordinator sends.

One tag versions every published artifact; see the channel adapter guide, section 17, for the versioning policy.

Tasks: `Tasks::new(http, gateway_url, service_token)` reads one task (`get`), moves its deadline (`extend`, answering the new `deadline_at`) and lists the capability's own tasks newest first (`list`, following `next_cursor`). An id that is not yours, unknown or erased is `GatewayError::NotFound`; a refused deadline is `GatewayError::InvalidDeadline` with the gateway's message.

Notices: `Notices::new(http, gateway_url, service_token).send(&Notice::new(principal, text).with_dedupe_key(key))` posts a short plain-text notice to a user who typed `/notices on <capability>` and answers `NoticeStatus::Queued` or `Duplicate` (a retry with the same dedupe key). No grant for that user, an expired grant or a user who is gone are all `GatewayError::NotGranted` (indistinguishable on purpose: ask the user whether they still want notices); the hourly budget is `GatewayError::RateLimited` (its `retry_after` is the gateway's, up to 3600 s, unlike the 60 s clamp of the other calls; wait that long, each retry is audited); the manifest must declare `uses.notices` (`403 not_declared` is `Refused`). Nothing is retried or queued by the client.

Background runs: `cargo run -p kubeclaw-capability-sdk --example background_runs --features gateway` (`examples/background_runs.rs`) gets a delegation, starts a run, waits for it, reads the result and handles `TaskEnded`.

Worked example: `cargo run -p kubeclaw-capability-sdk --example minimal_capability --features fetch` (`examples/minimal_capability.rs`) shows the fail-closed per-request verifier choice, an ordinary tool and a typed hook.
