# syntax=docker/dockerfile:1
FROM rust:1.98.1-slim-bookworm AS builder
WORKDIR /build
COPY . .
RUN cargo build --release -p kubeclaw-channel-matrix

# Distroless nonroot: no shell, no package manager, non-root UID by default.
# Pin by digest in the registry/Helm values (spec S6.4: "images pinned by
# digest") once this image is published -- left as a tag here since the
# digest doesn't exist until the first push. Mirrors
# reference/channel-web/Dockerfile exactly.
FROM gcr.io/distroless/cc-debian12:nonroot AS runtime
COPY --from=builder /build/target/release/kubeclaw-channel-matrix /usr/local/bin/kubeclaw-channel-matrix
USER nonroot:nonroot
ENTRYPOINT ["/usr/local/bin/kubeclaw-channel-matrix"]
