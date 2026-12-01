# syntax=docker/dockerfile:1
#
# Path-depends on kubeclaw-capability-sdk (KeyClient, VerifyingKeyRing::verify_identity,
# spec S5) -- a workspace sibling -- so, like crates/broker/Dockerfile and
# crates/coordinator/Dockerfile, the build context here must be the repo
# root: `docker build -f reference/capability-summarise/Dockerfile <repo-root>`.
FROM rust:1.98.1-alpine AS builder
RUN apk add --no-cache musl-dev
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY reference ./reference
COPY conformance ./conformance
RUN cargo build --release -p capability-summarise

# distroless static + :nonroot -- same T2 hardening reasoning as
# crates/broker/Dockerfile: no shell, no package manager, non-root UID by
# default. This process holds no signing key, only verify-only public
# material fetched over the network -- there is nothing here worth
# pivoting to even before this hardening.
FROM gcr.io/distroless/static-debian12:nonroot
COPY --from=builder /build/target/release/capability-summarise /usr/local/bin/capability-summarise
USER nonroot:nonroot
ENTRYPOINT ["/usr/local/bin/capability-summarise"]
