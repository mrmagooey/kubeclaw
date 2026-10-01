# syntax=docker/dockerfile:1
FROM rust:1.98.1-alpine AS builder
RUN apk add --no-cache musl-dev
WORKDIR /build
COPY Cargo.toml ./
COPY src ./src
RUN cargo build --release

# distroless static + :nonroot -- no shell, no package manager, non-root UID
# by default, read-only-rootfs compatible out of the box. Mirrors
# reference/tool-http-get's own Dockerfile exactly (spec
# docs/specs/2026-09-30-v2-tool-attachments.md §7).
FROM gcr.io/distroless/static-debian12:nonroot
COPY --from=builder /build/target/release/tool-workspace-read /usr/local/bin/tool-workspace-read
USER nonroot:nonroot
ENTRYPOINT ["/usr/local/bin/tool-workspace-read"]
