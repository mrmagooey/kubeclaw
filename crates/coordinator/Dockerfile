# syntax=docker/dockerfile:1
#
# Same reasoning as crates/broker/Dockerfile: kubeclaw-coordinator
# path-depends on kubeclaw-proto/kubeclaw-store/kubeclaw-broker/
# kubeclaw-policy, all workspace siblings, so the build context here must
# be the repo root - `docker build -f crates/coordinator/Dockerfile <repo-root>`.
FROM rust:1.98.1-alpine AS builder
RUN apk add --no-cache musl-dev
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY reference ./reference
COPY conformance ./conformance
RUN cargo build --release -p kubeclaw-coordinator -p kubeclaw-exec

# distroless static + :nonroot - no shell, no package manager, non-root UID
# by default. The coordinator holds no plaintext secret (it only ever
# mints capability tokens from the shared signing keyring), but it does
# hold live Kubernetes API and Postgres credentials in memory, so the same
# no-shell posture as the broker applies.
FROM gcr.io/distroless/static-debian12:nonroot
COPY --from=builder /build/target/release/kubeclaw-coordinator /usr/local/bin/kubeclaw-coordinator
COPY --from=builder /build/target/release/kubeclaw-exec /usr/local/bin/kubeclaw-exec
USER nonroot:nonroot
ENTRYPOINT ["/usr/local/bin/kubeclaw-coordinator"]
