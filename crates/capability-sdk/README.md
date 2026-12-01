# kubeclaw-capability-sdk

SDK for KubeClaw capabilities (MCP servers the coordinator calls). It verifies the identity token the coordinator sends with
every call and types the hook arguments and results.

```toml
kubeclaw-capability-sdk = { git = "https://github.com/mrmagooey/kubeclaw", tag = "v0.1.0", features = ["fetch"] }
```

| Feature | Adds |
|---------|------|
| (none)  | `VerifyingKeyRing` (verification, JWKS), `IdentityClaims`, `GroupClaim`, `PrincipalClaims`, `bearer_token`, the typed `hooks` |
| `fetch` | `KeyClient`: fetches the broker's `/keys` and refreshes on an unknown key id |
| `mint`  | `KeyRing`, a signing key ring. Authors do not need this: only the broker signs tokens in production; the capability conformance harness and tests use it |

```rust
use kubeclaw_capability_sdk::{bearer_token, KeyClient};

# async fn handle(client: &KeyClient, authorization: &str) -> anyhow::Result<()> {
let token = bearer_token(authorization).ok_or_else(|| anyhow::anyhow!("no bearer token"))?;
let claims = client.verify_with_refresh(token, "my-capability").await?;
println!("call is for principal {}", claims.principal);
# Ok(()) }
```

`verify_identity` accepts any `purpose`; fence the purposes with `verify_call`, `verify_probe`, `verify_lifecycle` and
`verify_task_event`. A TypeScript capability verifies the same tokens with a stock JOSE library against `/keys.jwks`
(capability author guide, section 5b).

One tag versions every published artifact; see the channel adapter guide, section 17, for the versioning policy.
