# KubeClaw v2 — release artifacts for the channel contract (forgejo issue #41)

STATUS: APPROVED — design decided via auto-develop (decision log D1–D9) and amended by a coherence
review (A1–A7), 2026-10-14. All amendments are folded in below; where an amendment overrode a
decision, only the amended form appears.
Base: `v2` @ `a565685a`. Branch `feat/release-artifacts`.

Binding context: `docs/channel-adapter-guide.md` §17 "Consuming the contract" (lines 722–767, already
merged: git dependency by `rev`, `default-features = false`, `tonic`/`prost` re-exports,
`CARGO_NET_GIT_FETCH_WITH_CLI`, vendoring option, harness via `cargo install --git`);
`docs/plans/2026-10-13-v2-forgejo-issue-fixes.md` Decision 22 ("Release tagging is the user's call").

## 1. Goal

Forgejo issue #41 (filed by the author of `kc-http-admin`): "`kubeclaw-proto` and
`kubeclaw-conformance-channel` are consumed only by workspace path dependencies … no document says
how an outside project gets either … the git dependency does not work in a clean build container or
CI job either … a tagged git dependency is enough; ship the conformance harness as a release binary
or image; add a 'running conformance' section."

Already merged: guide §17, the proto `schemas` default feature (`crates/proto/Cargo.toml:13-17`) and
the `tonic`/`prost` re-exports. Left open: **a release tag and a published harness binary/image.**
This spec makes the repository *releasable* and puts every outward action behind one script the
maintainer runs.

### 1.1 Decisions (binding)

| # | Decision |
|---|---|
| D1 | Outside Rust projects depend on the proto through a **tagged git dependency**. `kubeclaw-proto` and `kubeclaw-conformance-channel` are additionally made *packageable* (metadata, `version` on the path dependency) without being published anywhere. |
| D2 | One repo-wide tag `vX.Y.Z` equal to the workspace version (first: `v0.1.0`). While 0.x, a breaking wire change bumps the minor, an additive change bumps the patch. |
| D3 | The compatibility promise is written down (§3): additive-only within a `0.MINOR` line, Features negotiation, ignore unknown frames. No 1.0. |
| D4 | The harness ships as **both** a static binary (release asset) and a container image, from one build. |
| D5 | Automation is a local `scripts/release.sh VERSION [--publish] [--resume]`, dry-run by default. No Forgejo Actions workflow (the repo has 0 runners and 0 workflow runs; a workflow would never run). |
| D6 | The reported "401" is cargo's built-in git client, not the forge (the repo is public; anonymous `info/refs` returns 200). Documentation recommends `[net] git-fetch-with-cli = true` **only if the §6 gate shows it is needed**. |
| D7 | `kubeclaw-conformance-channel` depends on `kubeclaw-proto` with `default-features = false` and `version = "0.1.0"` (it does not use `schemas`). |
| D8 | The image is `gcr.io/distroless/static-debian12:nonroot` with the harness as ENTRYPOINT and default argument `0.0.0.0:9000` (a container's `127.0.0.1` is unreachable from outside). |
| D9 | Tests at all three levels (§8). |
| A1 | proto and conformance get `license.workspace = true`, `repository.workspace = true` and a `description`. The packaging integration test is **proto only**: conformance cannot be packaged until proto is on a registry, and this spec does not claim otherwise. |
| A2 | Both crates use `version.workspace = true`. `release.sh` asserts that every crate not marked `publish = false` carries the release version (workspace-inherited, or a path-dependency `version = "…"` literal). |
| A3 | `release.sh` has its own test (stub `git`/`curl`/`docker` on `PATH`, recording invocations). |
| A4 | `--publish` order: preflight all → annotated tag → push tag → create release → upload assets → push image. Each step is idempotent; `--resume` skips steps detected as complete via the API/registry. |
| A5 | The harness image is a new stage in `e2e/images.Dockerfile` reusing its single `rust:1.98.1` musl builder pin; no separate Dockerfile. |
| A6 | A clean-container cargo fetch experiment is a **hard gate** (§6); §17's wording follows the evidence. |
| A7 | Every other crate gets one line, `publish = false`. |

### 1.2 Non-goals

Publishing to crates.io or a Forgejo Cargo registry; a CI workflow or runner; a separate
`kubeclaw-channel-proto` crate; per-crate tags; semver 1.0; multi-architecture builds (x86_64 musl
only); attaching `channel.proto` or the `.crate` to the release; changing repository visibility;
Windows/macOS harness binaries (users on those platforms use the image or `cargo install --git`).

## 2. Cargo metadata

- Root `Cargo.toml` `[workspace.package]` (line 30) gains
  `repository = "https://github.com/mrmagooey/kubeclaw"`.
- `crates/proto/Cargo.toml`: add `license.workspace = true`, `repository.workspace = true`,
  `description = "Wire contract (protobuf/gRPC) between the KubeClaw coordinator and channel adapters"`.
  Its `version.workspace = true` already holds.
- `conformance/channel/Cargo.toml`: `version = "0.1.0"` (literal) becomes `version.workspace = true`;
  add the same three keys with `description = "Conformance harness for KubeClaw channel adapters (a fake coordinator)"`;
  line 20 becomes
  `kubeclaw-proto = { path = "../../crates/proto", version = "0.1.0", default-features = false }`.
  The literal `0.1.0` here is the one place a version bump must be made by hand; `release.sh`
  (§5) fails if it differs from the release version.
- `publish = false` is added to the other 21 first-party manifests (store, policy, broker,
  coordinator, `conformance/tool`, and the 16 `reference/*` crates; `crates/test-support` and `e2e`
  already have it). This prevents an accidental `cargo publish`.

## 3. Versioning and compatibility policy

Tag `vX.Y.Z` = the workspace version = every publishable crate's version. A single tag names a
proto and a harness built from the same commit, which must match.

Policy (written into guide §17 and `CHANGELOG.md`):

1. Within a `0.MINOR` line the wire contract changes **only additively**: new fields and messages,
   never a reused tag number, never a changed field meaning. An adapter built against `0.1.x`
   keeps working against any later `0.1.y` coordinator.
2. A breaking wire change bumps the minor (`0.2.0`) and is called out under "Changed" in the
   changelog.
3. Optional behaviour is negotiated through `Register.features`; an adapter must ignore frames and
   `oneof` payloads it does not recognise (guide §17 already says so).
4. The harness at tag `vX.Y.Z` checks the contract of `vX.Y.Z`; running it from a newer tag against an
   older adapter may report new checks as `WARN`/`FAIL`, which is the point.

## 4. Artifacts

For each release `vX.Y.Z`, three artifacts, all produced from one musl build:

| Artifact | Where | Name |
|---|---|---|
| Git tag | forgejo `mrmagooey/kubeclaw-core` | `vX.Y.Z` (annotated) |
| Static harness binary + checksum | attached to the forgejo release | `kubeclaw-conformance-channel-vX.Y.Z-x86_64-linux-musl` and `….sha256` (`sha256sum` format) |
| Harness image | forgejo container registry | `ghcr.io/mrmagooey/kubeclaw-conformance-channel:X.Y.Z` |

Build (A5): `e2e/images.Dockerfile`'s `builder-musl` stage (line 24, `rust:1.98.1-alpine`) adds
`-p kubeclaw-conformance-channel` to its single `cargo build --release` and copies
`kubeclaw-conformance-channel` into `/out`; a new runtime stage `conformance-channel` is:

```dockerfile
FROM gcr.io/distroless/static-debian12:nonroot AS conformance-channel
COPY --from=builder-musl /out/kubeclaw-conformance-channel /usr/local/bin/kubeclaw-conformance-channel
USER nonroot:nonroot
EXPOSE 9000
ENTRYPOINT ["/usr/local/bin/kubeclaw-conformance-channel"]
CMD ["0.0.0.0:9000"]
```

`e2e/build-images.sh`'s `IMAGES` list is **not** changed: the image is not part of the e2e cluster
set; `release.sh` builds the `conformance-channel` target directly. The binary is extracted with
`docker create` + `docker cp` (distroless has no shell, `create`/`cp` do not need one).

Because the stage shares the combined `cargo build` with the other musl crates, Cargo feature
unification may enable proto's `schemas` in the shipped binary even though D7 declares the
dependency without it. This is accepted (§9 risk R2); correctness is unaffected.

## 5. `scripts/release.sh VERSION [--publish] [--resume]`

`VERSION` is `X.Y.Z` (no leading `v`). Environment overrides exist for the test (§8) and have
production defaults: `RELEASE_FORGE_URL` (`https://forge.example`), `RELEASE_REPO`
(`mrmagooey/kubeclaw-core`), `RELEASE_REMOTE` (`forgejo`), `RELEASE_BRANCH` (`v2`),
`RELEASE_REGISTRY_HOST` (`forge.example`), `RELEASE_IMAGE_REPO`
(`$RELEASE_REGISTRY_HOST/mrmagooey/kubeclaw-conformance-channel`), `NETRC` (`~/.netrc`).

**Erratum (R3b-2, `docs/specs/2026-12-02-v2-release-chart.md`).** `RELEASE_BRANCH` now defaults to `main` (the text above names `v2`) and `RELEASE_REMOTE` to `origin`, so a publish needs `programme/arch-review` merged to `main` and pushed. The release also builds, smoke-checks and pushes the three core images `kubeclaw-broker`, `kubeclaw-coordinator` and `kubeclaw-operator` (tag `VERSION`) beside the conformance image, and refuses a `charts/kubeclaw/Chart.yaml` whose `version` or `appVersion` differs from `VERSION`.

**Phase 0 — preflight (both modes; nothing is built or changed):**
tools present (`git cargo docker curl sha256sum`); working tree clean; `CHANGELOG.md` has a
`## [VERSION]` heading; the version check of A2 (workspace version == VERSION; every publishable
crate inherits it; every `kubeclaw-*` path dependency with a `version = "…"` literal equals VERSION).
`--publish` adds: tag `vVERSION` absent locally and on the remote (with `--resume` it may exist, but
must point at `HEAD`); `HEAD` is `$RELEASE_REMOTE/$RELEASE_BRANCH` or an ancestor of it (after
`git fetch`); `$NETRC` has a `machine` entry for the forge host; the docker client config has an
`auths` entry (or a credential store) for the registry host. The last check is best-effort — a
rejected token is only discovered at the image push, which is why that step is last and resumable.

**Phase 1 — build and verify (both modes; writes only `dist/`, which is gitignored):**
`cargo test -p kubeclaw-proto -p kubeclaw-conformance-channel`; `scripts/check-packaging.sh`
(§8.2); `docker build --target conformance-channel` on the **host** docker daemon
(`DOCKER_HOST` & co. unset, as `e2e/build-images.sh` does); extract the binary to `dist/`; assert it
is statically linked (`ldd` reports "not a dynamic executable"); `sha256sum` it; extract the
CHANGELOG section to `dist/RELEASE_NOTES-vVERSION.md`; run `scripts/verify-release-artifacts.sh`
(§8.3) on the binary and the image.

**Dry run** (no `--publish`) stops here and prints the exact commands `--publish` would run.

**Phase 2 — publish (`--publish` only; the maintainer runs it):**
1. `git tag -a vVERSION -m "KubeClaw vVERSION"` (skipped if present);
2. `git push $RELEASE_REMOTE refs/tags/vVERSION` (skipped if the remote has it);
3. `POST /api/v1/repos/$RELEASE_REPO/releases` via `curl --netrc` with the notes (skipped if
   `GET …/releases/tags/vVERSION` is 200);
4. `POST …/releases/{id}/assets?name=…` for the binary and the checksum (each skipped if the release
   already lists an asset of that name);
5. `docker tag` + `docker push $RELEASE_IMAGE_REPO:VERSION` (skipped if `docker manifest inspect` succeeds).

A failure in Phase 0 or Phase 1 never reaches step 1: **no tag is created unless every check and
the build passed.** After a failure in 2–5, fix the cause and re-run with `--resume`.

## 6. Hard gate — can a clean build container fetch the git dependency?

Evidence, not assertion (D6). Before any documentation wording is changed, run
`scripts/verify-consumer.sh --rev <sha>` (created in plan Task 1): in a throwaway `docker run`
of `rust:1.98.1` (the full image, which has `git`; `slim` does not) with **no credentials** — no
mounted `~/.netrc`, `~/.gitconfig`, `~/.ssh` or `~/.cargo`, an empty `HOME` — a consumer crate declaring

```toml
kubeclaw-proto = { git = "https://github.com/mrmagooey/kubeclaw.git", rev = "<sha>", default-features = false }
```

runs `cargo fetch` twice: with `CARGO_NET_GIT_FETCH_WITH_CLI` **unset** and with it set to `true`.
`<sha>` is a commit already on the forge (`a565685a`, the current `forgejo/v2`). The result decides
§17's wording:

| built-in git | `…WITH_CLI=true` | Guide §17 says |
|---|---|---|
| fails | succeeds | the consumer's `.cargo/config.toml` must contain `[net]\ngit-fetch-with-cli = true` (and why); this is the expected outcome given the issue's report |
| succeeds | succeeds | the setting is not needed; keep one sentence for private mirrors and authenticated remotes |
| fails | fails | **stop.** Do not claim a git dependency works. §17 recommends vendoring the `.proto` (option B) and the harness via the release binary/image; report to the maintainer and open a follow-up on the forge. Tasks 2–4 may still proceed (they do not depend on the git fetch); Task 5's §17 text follows this row |

If the container cannot reach the forge at all (no network), the gate is **blocked**, not passed:
report it; do not guess a row. The gate is rerun by the maintainer after publishing, with
`--tag v0.1.0` (hand-off, §7).

## 7. Outward actions (user-run)

The tag push, forgejo release creation, asset upload and image push are performed **only** by
`scripts/release.sh VERSION --publish`, **run by the maintainer**. The implementation of this spec
never: creates or pushes a tag; calls any forgejo `POST`/`PUT`/`DELETE`; runs `docker push` or
`docker login`; changes repository visibility; or runs `release.sh --publish`. The implementation
runs `release.sh VERSION` (dry run) only. The `--publish` code path is exercised solely against
stubs (§8.1).

Maintainer hand-off, in order: (1) review and merge `feat/release-artifacts` into `v2` and push `v2`
to forgejo; (2) put forge credentials in `~/.netrc` and `docker login forge.example`; (3)
`scripts/release.sh 0.1.0` (dry run, review `dist/`), then `scripts/release.sh 0.1.0 --publish`;
(4) verify as a stranger would: `scripts/verify-consumer.sh --tag v0.1.0` and
`docker run --rm -p 9000:9000 ghcr.io/mrmagooey/kubeclaw-conformance-channel:0.1.0`
against the reference adapter; (5) close #41.

## 8. Testing (all three levels)

### 8.1 Unit — `scripts/tests/release_test.sh`
`release.sh` run in a fixture git repository (with a bare "remote") with `git`, `curl`, `docker`,
`cargo` and `ldd` replaced by stubs on `PATH` that append their argv to a log (`git` delegates to the
real git except `push`, which only logs). Cases: a dry run issues no `git tag -a`, no `git push`, no
`curl` POST, no `docker push`, and writes the `dist/` files; each of {dirty tree, tag exists, HEAD not
contained in the remote branch, missing netrc entry, no registry login, version mismatch} exits
non-zero, names the cause, and leaves the log with no `tag -a`/`push`/POST/`docker push`; a happy-path
`--publish` produces the A4 order exactly (tag, push tag, release POST, asset POSTs, image push);
`--resume` skips a step whose API check says done. Mutation check: delete the `--publish` guard around
step 1 and the dry-run test must fail.

### 8.2 Integration — `scripts/check-packaging.sh`
`cargo package -p kubeclaw-proto --allow-dirty` (with Cargo's own verification build, so the crate
builds from the `.crate` contents alone). Then extracts the `.crate` into a temp dir and builds a throwaway
out-of-workspace consumer crate (own `CARGO_TARGET_DIR`, the workspace `Cargo.lock` copied in to pin
versions) that depends on it with `default-features = false`, uses `kubeclaw_proto::{prost, tonic}`
and `kubeclaw_proto::channel::ChannelMsg`, and asserts `cargo tree -e normal` does not list
`jsonschema` (`serde_json`/`once_cell` can arrive transitively through tonic, so they are not asserted). conformance is deliberately not packaged (A1).

### 8.3 End to end — `scripts/verify-release-artifacts.sh BINARY IMAGE`
The *built artifacts* (not the source build) run the existing CLI end-to-end test
`conformance/channel/tests/cli.rs` against the real `reference/channel-http` adapter: once with the
static binary and once with `docker run --rm --network host IMAGE` as the harness process, selected by
the new env var `KUBECLAW_CONFORMANCE_CMD` (default unchanged: the cargo-built binary). Both must exit
0. It also asserts the binary is static. Run by `release.sh` Phase 1 and by the implementation as the
gate for plan Task 3.

Not applicable: no HTTP/CLI surface of the coordinator changes; no database; no Kubernetes e2e
cluster is needed or touched.

## 9. Risks

- R1 The Forgejo release/asset API and `curl --netrc` basic-auth path are exercised only against stubs
  before the first real publish (the implementation may not call them). Mitigation: the script is
  resumable, step-ordered tag-first; the first publish is watched by the maintainer. Accepted.
- R2 Feature unification (§4) can put `jsonschema` in the shipped binary: size only.
- R3 A tag is low-reversibility once pushed (D2). Hence the maintainer pushes it.
- R4 The registry-login preflight is best-effort (§5): a bad token surfaces at the last step; resume
  fixes it without re-tagging.
- R5 The version literal in `conformance/channel/Cargo.toml` is a manual bump point; guarded by the
  release preflight, not by the compiler.
- R6 If the §6 gate is "both fail", the headline of the issue (a usable tagged git dependency) is not
  achievable by documentation alone; the spec's fallback is the vendoring/binary path.
- R7 x86_64 only; the image will not run on arm64 hosts without emulation. Documented, not solved.

### 6.1 Gate result (2026-10-14, `scripts/verify-consumer.sh --rev a565685a`)

    builtin-git: PASS
    git-cli: PASS

Row of the §6 table that applies: 2, **provisionally**. This run was made from a LAN host: `forge.example` resolved to 192.0.2.33 (RFC1918), so the PASS proves only LAN reachability. The reporter's 401 may come from the external path (e.g. a reverse proxy in front of the forge), which this run cannot see. The maintainer must rerun `scripts/verify-consumer.sh --tag v0.1.0` from an external network after publishing, before closing #41. Guide §17 wording meanwhile: the `git-fetch-with-cli` setting was not needed from the LAN, so say it is recommended for private mirrors and authenticated remotes, and note that it is unverified from outside until the external rerun.
