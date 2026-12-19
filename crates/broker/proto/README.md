# Vendored Envoy API protos (N3)

The minimal closure for the two services the broker serves to Envoy
(`envoy/service/auth/v3/external_auth.proto`, `envoy/service/accesslog/v3/als.proto`):
21 files, server code only (`build.rs`). The well-known `google/protobuf/*` files come
from `protoc-bin-vendored`'s include directory.

| Files | Source | Pin |
|---|---|---|
| `envoy/**` (14 files) | https://github.com/envoyproxy/envoy `api/` | tag `v1.40.2`, commit `b2d89e0ae53916f28770771fbdd49c5c99c5c5a2` |
| `udpa/annotations/*`, `xds/annotations/v3/status.proto`, `xds/core/v3/context_params.proto` (5 files) | https://github.com/cncf/xds | `ee656c7534f5d7dc23d44dd611689568f72017a6` (`xds` module `0.0.0-20251210-ee656c7` in `api/MODULE.bazel` of envoy v1.40.2) |
| `validate/validate.proto` | https://github.com/bufbuild/protoc-gen-validate | tag `v1.3.3`, commit `92b9a7df69ca9f71bfc492f7a90adf4d36eab569` (`protoc-gen-validate` `1.3.3.envoy` module) |
| `google/rpc/status.proto` | https://github.com/googleapis/googleapis | `2193a2bfcecb92b92aad7a4d81baa428cafd7dfd` (`googleapis` `0.0.0-20251003-2193a2bf` module) |

The pins are the ones Envoy v1.40.2's `api/MODULE.bazel` resolves. To refresh, fetch
the same relative paths at the new commits; do not edit the files by hand.
