# syntax=docker/dockerfile:1
#
# Unlike reference/tool-http-get, this crate path-depends on kubeclaw-proto
# (a workspace sibling), so the build context here must be the repo root,
# not this directory - `docker build -f crates/broker/Dockerfile <repo-root>`.
# Cargo also needs every workspace member's Cargo.toml present to resolve
# the workspace at all, even though only kubeclaw-broker's own dependency
# graph actually gets compiled below.
FROM rust:1.98.1-alpine AS builder
RUN apk add --no-cache musl-dev
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY reference ./reference
COPY conformance ./conformance
RUN cargo build --release -p kubeclaw-broker

# distroless static + :nonroot - no shell, no package manager, non-root UID
# by default. Matches the T3 reasoning in reference/tool-http-get/Dockerfile,
# except the broker is the one component that legitimately holds plaintext
# secrets in memory - the point here is no on-disk shell/tools for a
# breakout to pivot to, not "nothing worth protecting."
FROM gcr.io/distroless/static-debian12:nonroot
COPY --from=builder /build/target/release/kubeclaw-broker /usr/local/bin/kubeclaw-broker
USER nonroot:nonroot
ENTRYPOINT ["/usr/local/bin/kubeclaw-broker"]
