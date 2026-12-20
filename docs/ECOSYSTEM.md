# Ecosystem and compatibility

Every satellite is a separate repository; none is on GitHub yet. "Pin" is the core revision the repository builds or tests against;
"current" compares it with this checkout. The channel contract is `kubeclaw.channel.v1`; the `kubeclaw-proto` crate in this
repository declares version `0.1.0` and no tag exists yet. The SDK crates in this repository (`kubeclaw-capability-sdk`,
`kubeclaw-channel-sdk`) are the supported way to build a Rust adapter or capability; no satellite below has been migrated to
them yet (they keep their own link and verification code and pin a commit).

| Repository | Purpose | Remote | Core pin | Contract and status |
|---|---|---|---|---|
| `kubeclaw-channel-signal` | Signal channel adapter (Rust; acks, tool events, retractions, typing, group forwarding, rosters) | not yet on GitHub | `0e7c750f` (git `rev` for `kubeclaw-proto` and the conformance crate) | `channel.proto` is unchanged since the pin, so the wire contract is current; the pin is behind core (as of `9dc7197a`, 182 commits; `git log --oneline 0e7c750f..HEAD` shows the current gap) |
| `kc-http-channel` (kc-web-channel) | Web chat adapter, OIDC or local users mode | not yet on GitHub | `46962f58` (git `rev` for `kubeclaw-proto`) | Behind: `channel.proto` has gained fields since (for example the thinking and roster frames); it does not honour `inbound_consumed_secret` yet (its CHANGELOG) |
| `kubeclaw-capability-rag` | Long-term conversational memory capability (TypeScript MCP server on Qdrant) | not yet on GitHub | `46962f58` (default `KUBECLAW_REF` of its e2e; its README says "at or after") | No proto dependency; behind this checkout, not re-pinned |
| `kubeclaw-capability-transcription` | Speech-to-text hook capability (`kubeclaw.on_attachment`) | not yet on GitHub | `46962f58` (default `KUBECLAW_REF` of its e2e) | No proto dependency; behind this checkout, not re-pinned |
| `kubeclaw-capability-workflow` | `workflow_run`: a background tool Job that runs a DAG of LLM calls | not yet on GitHub | `46962f58` (default `KUBECLAW_REF` of its e2e) | No proto dependency; behind this checkout, not re-pinned |
| `kc-approval-ui` | Web UI for approving or denying one's own pending tool calls, plus activity and tools pages | not yet on GitHub | none in code; README says core `main` at or after `41f3d5ba` (structured approvals, an ancestor of this checkout) | Talks to the admin API, not the channel contract |
