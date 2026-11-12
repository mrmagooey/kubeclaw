# syntax=docker/dockerfile:1
FROM rust:1.98.1-slim-bookworm AS builder
WORKDIR /build
COPY . .
RUN cargo build --release -p kubeclaw-tcp-echo

FROM gcr.io/distroless/cc-debian12:nonroot AS runtime
COPY --from=builder /build/target/release/kubeclaw-tcp-echo /usr/local/bin/kubeclaw-tcp-echo
USER nonroot:nonroot
ENTRYPOINT ["/usr/local/bin/kubeclaw-tcp-echo"]
