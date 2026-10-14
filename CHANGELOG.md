# Changelog

All notable changes to the KubeClaw channel contract (`kubeclaw-proto`) and conformance harness
(`kubeclaw-conformance-channel`) are recorded here. Format: Keep a Changelog. Versions: see
`docs/channel-adapter-guide.md` section 17 (the compatibility policy).

## [Unreleased]

## [0.1.0] - 2026-10-14

First tagged release. One repo-wide tag covers the proto and the harness built from the same commit.

### Added
- Channel contract `kubeclaw.channel.v1` (`crates/proto/proto/kubeclaw/channel/v1/channel.proto`) and the
  `kubeclaw-proto` crate, with the `schemas` default feature (disable with `default-features = false`)
  and `tonic`/`prost` re-exports.
- Conformance harness `kubeclaw-conformance-channel`: a fake coordinator your adapter dials; prints
  PASS/FAIL/WARN and exits 0 / 1 / 2 (`--scheme` selects the verification scheme).
- Release artifacts: a static x86_64 Linux binary and a container image
  (`ghcr.io/mrmagooey/kubeclaw-conformance-channel:0.1.0`).
