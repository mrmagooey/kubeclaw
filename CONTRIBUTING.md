# Contributing

## What's accepted

- New channel types (Telegram, Discord, Slack, etc.) — each is its own OCI image and repo (`kubeclaw-channel-<type>`), built from `kubeclaw-channel-template`, not code in this repo. See [docs/DEVELOPING_A_CHANNEL.md](docs/DEVELOPING_A_CHANNEL.md) and [docs/ADDING_A_CHANNEL.md](docs/ADDING_A_CHANNEL.md) for the `Channel` interface contract and how to author and register a new type's image.
- Bug fixes, security fixes, simplifications, reducing code — in this repo (`kubeclaw-core`, the orchestrator) or in the relevant channel/capability repo.
- Capability pods (MCP servers, model-server adapters, `kind: "service"` images) — wire via Helm `capabilities:` values or the admin shell's `install_capability`, and document in [docs/INSTALLING_A_CHANNEL.md](docs/INSTALLING_A_CHANNEL.md).

## How to contribute a new channel type

A channel type is a separate repo/image, not a PR against `kubeclaw-core`:

1. Clone `kubeclaw-channel-template` and implement the `Channel` interface from [docs/ADDING_A_CHANNEL.md](docs/ADDING_A_CHANNEL.md) — see [docs/DEVELOPING_A_CHANNEL.md](docs/DEVELOPING_A_CHANNEL.md) for the full authoring guide (JID conventions, capability declarations, the channel pod contract, conformance suite).
2. Build and publish the image, then register it with `register_channel_manifest` (admin shell) or `channelManifests.<type>` (Helm values) — see [docs/INSTALLING_A_CHANNEL.md](docs/INSTALLING_A_CHANNEL.md) — so an operator can install it.
3. Open a PR against the channel's own repo. Only orchestrator-side plumbing (e.g. a new `channelImageAllowlist` entry, a wire-protocol change in `proto/`) belongs in a `kubeclaw-core` PR.

## Testing

Run the full suite before submitting:

```bash
npm run typecheck
npm test
```

For changes touching K8s manifests or the orchestrator's pod-spec construction:

```bash
npm run test:e2e -- <relevant-test-file>
```

The e2e suites run against a real minikube cluster and have non-obvious setup
(image build/tagging, rebuild env vars, and the sidecar-vs-istio
credential-injection run order). See [docs/TESTING.md](docs/TESTING.md) for the
full workflow.
