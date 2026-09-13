# syntax=docker/dockerfile:1
#
# Standalone crate (no workspace path deps), so — unlike crates/broker's
# Dockerfile — the build context here is this directory, not the repo root:
# `docker build -f reference/fake-llm/Dockerfile reference/fake-llm`.
FROM rust:1.98.1-alpine AS builder
RUN apk add --no-cache musl-dev
WORKDIR /build
COPY Cargo.toml ./
COPY src ./src
RUN cargo build --release --bin fake-llm

# distroless static + :nonroot - same T2/T3 hardening reasoning as
# reference/tool-http-get and crates/broker: no shell, no package manager,
# non-root UID by default. fake-llm never holds a real credential itself —
# the broker is what stamps one before any request reaches it — so there is
# nothing here worth pivoting to even before this hardening.
FROM gcr.io/distroless/static-debian12:nonroot
COPY --from=builder /build/target/release/fake-llm /usr/local/bin/fake-llm
USER nonroot:nonroot
ENTRYPOINT ["/usr/local/bin/fake-llm"]
