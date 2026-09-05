# proto/

Four versioned packages: `kubeclaw.channel.v1`, `kubeclaw.capability.v1`,
`kubeclaw.manifest.v1`, `kubeclaw.credential.v1`. See
`docs/superpowers/specs/2026-09-02-repo-split-design.md` section 2.

Consumers outside this repo (channel and capability repos) do not run the
buf toolchain — they vendor the generated TypeScript under `src/gen/`
directly via a copy script (e.g. `kubeclaw-channel-template`'s
`scripts/sync-from-core.sh`). Treat `src/gen/**/*_pb.ts` as public API: a
breaking proto change is a breaking change for every vendored copy.
