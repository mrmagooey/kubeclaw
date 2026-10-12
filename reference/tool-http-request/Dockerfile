# syntax=docker/dockerfile:1
FROM rust:1.98.1-alpine AS builder
RUN apk add --no-cache musl-dev
WORKDIR /build
COPY Cargo.toml ./
COPY src ./src
RUN cargo build --release

# distroless static + :nonroot, same T3 posture as tool-http-get: no shell, no package manager,
# non-root UID, read-only-rootfs compatible, no Kubernetes SA token in the Job pod.
FROM gcr.io/distroless/static-debian12:nonroot
COPY --from=builder /build/target/release/tool-http-request /usr/local/bin/tool-http-request
USER nonroot:nonroot
ENTRYPOINT ["/usr/local/bin/tool-http-request"]
