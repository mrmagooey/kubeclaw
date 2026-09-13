# syntax=docker/dockerfile:1
FROM rust:1.98.1-alpine AS builder
RUN apk add --no-cache musl-dev
WORKDIR /build
COPY Cargo.toml ./
COPY src ./src
RUN cargo build --release

# distroless static + :nonroot — no shell, no package manager, non-root UID
# by default, read-only-rootfs compatible out of the box. This is the T3
# tier (spec §3): the tool Job pod carries no Kubernetes SA token and needs
# no writable state, so there is nothing here for a breakout to pivot to.
FROM gcr.io/distroless/static-debian12:nonroot
COPY --from=builder /build/target/release/tool-http-get /usr/local/bin/tool-http-get
USER nonroot:nonroot
ENTRYPOINT ["/usr/local/bin/tool-http-get"]
