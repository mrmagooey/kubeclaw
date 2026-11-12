# syntax=docker/dockerfile:1
FROM rust:1.98.1-slim-bookworm AS builder
WORKDIR /build
COPY . .
RUN cargo build --release -p kubeclaw-channel-irc

# Distroless nonroot: no shell, no package manager, non-root UID by default.
# Mirrors reference/channel-matrix/Dockerfile and reference/channel-web/Dockerfile.
FROM gcr.io/distroless/cc-debian12:nonroot AS runtime
COPY --from=builder /build/target/release/kubeclaw-channel-irc /usr/local/bin/kubeclaw-channel-irc
USER nonroot:nonroot
ENTRYPOINT ["/usr/local/bin/kubeclaw-channel-irc"]
