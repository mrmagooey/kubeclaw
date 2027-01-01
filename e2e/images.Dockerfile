# (No "# syntax=" directive: the built-in BuildKit frontend supports RUN --mount
# cache mounts, and omitting it avoids a registry round trip on every build.)
#
# e2e-only image set: ONE shared cargo build per libc flavour, one
# `--target <name>` runtime stage per image. Built on the HOST docker daemon
# by e2e/build-images.sh (persistent BuildKit cache) and loaded into minikube.
# Context is the repo root. Production images keep using the per-crate
# Dockerfiles (crates/broker/Dockerfile, crates/coordinator/Dockerfile).
#
# Two builders because the old per-crate Dockerfiles used two flavours and the
# runtime bases are kept exactly as they were:
#   musl   (rust alpine)   -> distroless/static   (broker, coordinator, ...)
#   glibc  (rust bookworm) -> distroless/cc       (channel-*, tcp-echo)
# Rust version below must match rust-toolchain.toml (channel) and the per-crate
# Dockerfiles (rust:1.98.1-*); bump them together.
# Freshness: cargo fingerprints workspace crates by source mtime, and COPY'd mtimes come
# from the host (older after a branch switch/merge), so a persistent target cache could
# reuse a STALE workspace lib. e2e/cargo-fresh.sh makes freshness content-based: all
# sources get a fixed old mtime, and only files whose sha256 changed since the last
# successful build (list kept in the target cache) are touched. See that script.
# The cache-mounted target dir makes a one-file change an incremental compile;
# the binaries are copied out of it because cache mounts are not in the layer.
# Cargo profile: build arg KUBECLAW_E2E_CARGO_PROFILE, default `release` here so every
# caller that does not ask (scripts/release.sh builds the released conformance kits from
# this file) keeps release binaries. e2e/build-images.sh passes `e2e` (root Cargo.toml
# [profile.e2e]: opt-level 1, incremental, 256 codegen units) unless the environment sets
# KUBECLAW_E2E_CARGO_PROFILE=release. Each profile has its own output dir in the one
# target cache (target/release, target/e2e; `dev` is target/debug) and its own
# cargo-fresh list, so switching profiles never makes the other profile's artifacts look
# current.

FROM rust:1.98.1-alpine AS builder-musl
RUN apk add --no-cache musl-dev
WORKDIR /build
COPY e2e/cargo-fresh.sh /usr/local/bin/cargo-fresh.sh
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY reference ./reference
COPY conformance ./conformance
ARG KUBECLAW_E2E_CARGO_PROFILE=release
# Optional cap on parallel compiler jobs (cargo reads CARGO_BUILD_JOBS). Unset: one per CPU. A release build of the coordinator
# with one job per CPU can exhaust memory on a host with many CPUs and little RAM; .github/workflows/images.yml sets it.
ARG CARGO_BUILD_JOBS
RUN --mount=type=cache,id=kubeclaw-e2e-cargo-registry,sharing=locked,target=/usr/local/cargo/registry \
    --mount=type=cache,id=kubeclaw-e2e-cargo-git,sharing=locked,target=/usr/local/cargo/git \
    --mount=type=cache,id=kubeclaw-e2e-target-musl,sharing=locked,target=/build/target \
    cargo-fresh.sh prepare \
 && cargo build --profile "${KUBECLAW_E2E_CARGO_PROFILE}" \
      -p kubeclaw-broker -p kubeclaw-coordinator -p kubeclaw-exec \
      -p capability-echo -p capability-summarise -p capability-external \
      -p capability-auth-proxy \
      -p tool-http-get -p tool-http-request -p tool-workspace-read -p tool-slow -p echo-args -p fake-llm \
      -p kubeclaw-store -p kubeclaw-flow-reader \
      -p kubeclaw-conformance-channel -p kubeclaw-conformance-capability \
 && cargo-fresh.sh commit \
 && case "${KUBECLAW_E2E_CARGO_PROFILE}" in dev) PROFILE_DIR=debug ;; *) PROFILE_DIR="${KUBECLAW_E2E_CARGO_PROFILE}" ;; esac \
 && mkdir /out \
 && for b in kubeclaw-broker kubeclaw-coordinator kubeclaw-exec kubeclaw-admin kubeclaw-store kubeclaw-flow-reader capability-echo capability-summarise capability-external \
             capability-auth-proxy fake-upstream-mcp \
             tool-http-get tool-http-request tool-workspace-read tool-slow echo-args fake-llm \
             kubeclaw-conformance-channel kubeclaw-conformance-capability; do \
      cp "target/${PROFILE_DIR}/$b" /out/; \
    done

FROM rust:1.98.1-slim-bookworm AS builder-glibc
WORKDIR /build
COPY e2e/cargo-fresh.sh /usr/local/bin/cargo-fresh.sh
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY reference ./reference
COPY conformance ./conformance
ARG KUBECLAW_E2E_CARGO_PROFILE=release
# Optional cap on parallel compiler jobs (cargo reads CARGO_BUILD_JOBS). Unset: one per CPU. A release build of the coordinator
# with one job per CPU can exhaust memory on a host with many CPUs and little RAM; .github/workflows/images.yml sets it.
ARG CARGO_BUILD_JOBS
RUN --mount=type=cache,id=kubeclaw-e2e-cargo-registry-glibc,sharing=locked,target=/usr/local/cargo/registry \
    --mount=type=cache,id=kubeclaw-e2e-cargo-git-glibc,sharing=locked,target=/usr/local/cargo/git \
    --mount=type=cache,id=kubeclaw-e2e-target-glibc,sharing=locked,target=/build/target \
    cargo-fresh.sh prepare \
 && cargo build --profile "${KUBECLAW_E2E_CARGO_PROFILE}" \
      -p kubeclaw-channel-local -p kubeclaw-channel-web \
      -p kubeclaw-channel-matrix -p kubeclaw-channel-irc -p kubeclaw-tcp-echo -p kubeclaw-channel-device \
 && cargo-fresh.sh commit \
 && case "${KUBECLAW_E2E_CARGO_PROFILE}" in dev) PROFILE_DIR=debug ;; *) PROFILE_DIR="${KUBECLAW_E2E_CARGO_PROFILE}" ;; esac \
 && mkdir /out \
 && for b in kubeclaw-channel-local kubeclaw-channel-web kubeclaw-channel-matrix \
             kubeclaw-channel-irc kubeclaw-tcp-echo kubeclaw-channel-device; do \
      cp "target/${PROFILE_DIR}/$b" /out/; \
    done

# ---- runtime stages: distroless static (musl binaries) ----
FROM gcr.io/distroless/static-debian12:nonroot AS broker
COPY --from=builder-musl /out/kubeclaw-broker /usr/local/bin/kubeclaw-broker
USER nonroot:nonroot
ENTRYPOINT ["/usr/local/bin/kubeclaw-broker"]

FROM gcr.io/distroless/static-debian12:nonroot AS coordinator
COPY --from=builder-musl /out/kubeclaw-coordinator /usr/local/bin/kubeclaw-coordinator
COPY --from=builder-musl /out/kubeclaw-exec /usr/local/bin/kubeclaw-exec
USER nonroot:nonroot
ENTRYPOINT ["/usr/local/bin/kubeclaw-coordinator"]

# Root on purpose: the Hubble socket is `srw-rw---- root root` (deploy/components/hubble-egress hardens the pod around it).
FROM gcr.io/distroless/static-debian12 AS kubeclaw-flow-reader
COPY --from=builder-musl /out/kubeclaw-flow-reader /usr/local/bin/kubeclaw-flow-reader
USER 0:0
ENTRYPOINT ["/usr/local/bin/kubeclaw-flow-reader"]

FROM gcr.io/distroless/static-debian12:nonroot AS capability-echo
COPY --from=builder-musl /out/capability-echo /usr/local/bin/capability-echo
USER nonroot:nonroot
ENTRYPOINT ["/usr/local/bin/capability-echo"]

FROM gcr.io/distroless/static-debian12:nonroot AS capability-summarise
COPY --from=builder-musl /out/capability-summarise /usr/local/bin/capability-summarise
USER nonroot:nonroot
ENTRYPOINT ["/usr/local/bin/capability-summarise"]

FROM gcr.io/distroless/static-debian12:nonroot AS capability-external
COPY --from=builder-musl /out/capability-external /usr/local/bin/capability-external
USER nonroot:nonroot
ENTRYPOINT ["/usr/local/bin/capability-external"]

FROM gcr.io/distroless/static-debian12:nonroot AS capability-auth-proxy
COPY --from=builder-musl /out/capability-auth-proxy /usr/local/bin/capability-auth-proxy
COPY --from=builder-musl /out/fake-upstream-mcp /usr/local/bin/fake-upstream-mcp
USER nonroot:nonroot
ENTRYPOINT ["/usr/local/bin/capability-auth-proxy"]

FROM gcr.io/distroless/static-debian12:nonroot AS tool-http-get
COPY --from=builder-musl /out/tool-http-get /usr/local/bin/tool-http-get
USER nonroot:nonroot
ENTRYPOINT ["/usr/local/bin/tool-http-get"]

FROM gcr.io/distroless/static-debian12:nonroot AS tool-http-request
COPY --from=builder-musl /out/tool-http-request /usr/local/bin/tool-http-request
USER nonroot:nonroot
ENTRYPOINT ["/usr/local/bin/tool-http-request"]

FROM gcr.io/distroless/static-debian12:nonroot AS tool-workspace-read
COPY --from=builder-musl /out/tool-workspace-read /usr/local/bin/tool-workspace-read
USER nonroot:nonroot
ENTRYPOINT ["/usr/local/bin/tool-workspace-read"]

FROM gcr.io/distroless/static-debian12:nonroot AS tool-slow
COPY --from=builder-musl /out/tool-slow /usr/local/bin/tool-slow
USER nonroot:nonroot
ENTRYPOINT ["/usr/local/bin/tool-slow"]

# The command-template fixture (docs/specs/2026-11-26-v2-exec-templates.md): one static binary, no shell (the executor uses /proc only when present).
# The executor is copied in by the kubeclaw-exec-install init container and runs /echo-args directly.
FROM scratch AS tool-exec-fixture
COPY --from=builder-musl /out/echo-args /echo-args

# The sandbox-exec fixture (docs/specs/2026-11-26-v2-sandbox-exec.md section 5): alpine's busybox supplies /bin/cat, /bin/echo and
# /usr/bin/wget (busybox applets as symlinks; the links are asserted below so a base-image change fails the build, not a test).
# The `kubeclaw-exec-install` init container supplies the executor. Alpine 3.20 here is only a userland for the e2e fixture.
FROM alpine:3.20 AS tool-sandbox-fixture
RUN test -e /bin/cat && test -e /bin/echo && test -e /usr/bin/wget
USER 65532:65532

FROM gcr.io/distroless/static-debian12:nonroot AS fake-llm
COPY --from=builder-musl /out/fake-llm /usr/local/bin/fake-llm
USER nonroot:nonroot
ENTRYPOINT ["/usr/local/bin/fake-llm"]

# The operator tools image: static musl `kubeclaw-admin` and `kubeclaw-store` plus the quick start's POSIX sh bootstrap script
# (docs/specs/2026-12-01-v2-selfhost-first-run.md Q5; docs/specs/2026-12-02-v2-release-chart.md H3). It has NO default
# entrypoint: the quick start pod and the Helm chart's bootstrap hook each state their own command. Alpine supplies only
# busybox sh and coreutils-class applets: no package is installed. Built on request (not in e2e/build-images.sh's image set).
# The base tag is pinned to a minor series like tool-sandbox-fixture above; uid 65532 matches the other images' `nonroot`.
FROM alpine:3.20 AS operator
RUN addgroup -g 65532 -S operator \
 && adduser -S -D -H -u 65532 -G operator -s /sbin/nologin operator
COPY --from=builder-musl /out/kubeclaw-admin /usr/local/bin/kubeclaw-admin
COPY --from=builder-musl /out/kubeclaw-store /usr/local/bin/kubeclaw-store
COPY scripts/quickstart/quickstart-bootstrap.sh /usr/local/bin/quickstart-bootstrap.sh
USER 65532:65532
ENTRYPOINT []

# Released conformance harness (scripts/release.sh builds this target; not part of the e2e image set).
FROM gcr.io/distroless/static-debian12:nonroot AS conformance-channel
COPY --from=builder-musl /out/kubeclaw-conformance-channel /usr/local/bin/kubeclaw-conformance-channel
USER nonroot:nonroot
EXPOSE 9000
ENTRYPOINT ["/usr/local/bin/kubeclaw-conformance-channel"]
CMD ["0.0.0.0:9000"]

# Released capability conformance kit (scripts/release.sh builds this target; not part of the e2e image set).
# It serves /keys and /keys.jwks on --keys-bind (default 127.0.0.1:9100); pass --keys-bind 0.0.0.0:9100 in a container.
FROM gcr.io/distroless/static-debian12:nonroot AS conformance-capability
COPY --from=builder-musl /out/kubeclaw-conformance-capability /usr/local/bin/kubeclaw-conformance-capability
USER nonroot:nonroot
EXPOSE 9100
ENTRYPOINT ["/usr/local/bin/kubeclaw-conformance-capability"]

# ---- runtime stages: distroless cc (glibc binaries) ----
FROM gcr.io/distroless/cc-debian12:nonroot AS channel-local
COPY --from=builder-glibc /out/kubeclaw-channel-local /usr/local/bin/kubeclaw-channel-local
USER nonroot:nonroot
ENTRYPOINT ["/usr/local/bin/kubeclaw-channel-local"]

FROM gcr.io/distroless/cc-debian12:nonroot AS channel-web
COPY --from=builder-glibc /out/kubeclaw-channel-web /usr/local/bin/kubeclaw-channel-web
USER nonroot:nonroot
ENTRYPOINT ["/usr/local/bin/kubeclaw-channel-web"]

FROM gcr.io/distroless/cc-debian12:nonroot AS channel-device
COPY --from=builder-glibc /out/kubeclaw-channel-device /usr/local/bin/kubeclaw-channel-device
USER nonroot:nonroot
ENTRYPOINT ["/usr/local/bin/kubeclaw-channel-device"]

FROM gcr.io/distroless/cc-debian12:nonroot AS channel-matrix
COPY --from=builder-glibc /out/kubeclaw-channel-matrix /usr/local/bin/kubeclaw-channel-matrix
USER nonroot:nonroot
ENTRYPOINT ["/usr/local/bin/kubeclaw-channel-matrix"]

FROM gcr.io/distroless/cc-debian12:nonroot AS channel-irc
COPY --from=builder-glibc /out/kubeclaw-channel-irc /usr/local/bin/kubeclaw-channel-irc
USER nonroot:nonroot
ENTRYPOINT ["/usr/local/bin/kubeclaw-channel-irc"]

FROM gcr.io/distroless/cc-debian12:nonroot AS tcp-echo
COPY --from=builder-glibc /out/kubeclaw-tcp-echo /usr/local/bin/kubeclaw-tcp-echo
USER nonroot:nonroot
ENTRYPOINT ["/usr/local/bin/kubeclaw-tcp-echo"]
