# syntax=docker/dockerfile:1
#
# Like crates/broker/Dockerfile: the build context must be the repo root (`docker build -f crates/flow-reader/Dockerfile <repo-root>`),
# because Cargo needs every workspace member's Cargo.toml present to resolve the workspace.
FROM rust:1.98.1-alpine AS builder
RUN apk add --no-cache musl-dev
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY reference ./reference
COPY conformance ./conformance
RUN cargo build --release -p kubeclaw-flow-reader

# distroless static WITHOUT :nonroot: the Hubble socket is `srw-rw---- root root`, so the reader runs as root (uid 0). The pod
# compensates (deploy/components/hubble-egress): read-only root filesystem, every capability dropped, seccomp RuntimeDefault, no
# host network, the single socket file mounted read-only. The image has no shell or package manager.
FROM gcr.io/distroless/static-debian12
COPY --from=builder /build/target/release/kubeclaw-flow-reader /usr/local/bin/kubeclaw-flow-reader
USER 0:0
ENTRYPOINT ["/usr/local/bin/kubeclaw-flow-reader"]
