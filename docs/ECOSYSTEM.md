# Ecosystem and compatibility

Every satellite is a separate repository under the same GitHub account. "Pin" is the core revision the repository builds or tests against;
"current" compares it with this checkout. The channel contract is `kubeclaw.channel.v1`; the `kubeclaw-proto` crate in this
repository declares version `0.1.0` and no tag exists yet. The SDK crates in this repository (`kubeclaw-capability-sdk`,
`kubeclaw-channel-sdk`) are the supported way to build a Rust adapter or capability; no satellite below has been migrated to
them yet (they keep their own link and verification code and pin a commit).

| Repository | Purpose | Remote | Core pin | Contract and status |
|---|---|---|---|---|
| `kubeclaw-channel-signal` | Signal channel adapter (Rust; acks, tool events, retractions, typing, group forwarding, rosters) | https://github.com/mrmagooey/kubeclaw-channel-signal.git | `5001a815` (git `rev` for `kubeclaw-proto` and the conformance crate) | `channel.proto` is unchanged since the pin, so the wire contract is current; the pin is behind core (as of `454eb547`, 182 commits; `git log --oneline 5001a815..HEAD` shows the current gap) |
| `kc-http-channel` (kc-web-channel) | Web chat adapter, OIDC or local users mode | https://github.com/mrmagooey/kc-http-channel.git | `69d6d9e8` (git `rev` for `kubeclaw-proto`) | Behind: `channel.proto` has gained fields since (for example the thinking and roster frames); it does not honour `inbound_consumed_secret` yet (its CHANGELOG) |
| `kubeclaw-capability-rag` | Long-term conversational memory capability (TypeScript MCP server on Qdrant) | https://github.com/mrmagooey/kubeclaw-capability-rag.git | `69d6d9e8` (default `KUBECLAW_REF` of its e2e; its README says "at or after") | No proto dependency; behind this checkout, not re-pinned |
| `kubeclaw-capability-transcription` | Speech-to-text hook capability (`kubeclaw.on_attachment`) | https://github.com/mrmagooey/kubeclaw-capability-transcription.git | `69d6d9e8` (default `KUBECLAW_REF` of its e2e) | No proto dependency; behind this checkout, not re-pinned |
| `kubeclaw-capability-workflow` | `workflow_run`: a background tool Job that runs a DAG of LLM calls | https://github.com/mrmagooey/kubeclaw-capability-workflow.git | `69d6d9e8` (default `KUBECLAW_REF` of its e2e) | No proto dependency; behind this checkout, not re-pinned |
| `kc-approval-ui` | Web UI for approving or denying one's own pending tool calls, plus activity and tools pages | https://github.com/mrmagooey/kc-approval-ui.git | none in code; README says core `main` at or after `7252d88f` (structured approvals, an ancestor of this checkout) | Talks to the admin API, not the channel contract |
