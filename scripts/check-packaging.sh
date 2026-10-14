#!/usr/bin/env bash
# scripts/check-packaging.sh - integration test for the "packageable" claim (spec §8.2).
# Packages kubeclaw-proto, unpacks the resulting .crate, and builds a throwaway OUT-OF-WORKSPACE
# consumer against the unpacked crate with default-features = false. conformance is deliberately
# not packaged: it cannot be until proto is on a registry (amendment A1).
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"
export PATH="$HOME/.cargo/bin:$PATH"
WORK="$(mktemp -d)"; trap 'rm -rf "$WORK"' EXIT
TARGET="${CARGO_TARGET_DIR:-$ROOT/target}"

VERSION="$(awk '/^\[/{f=($0=="[workspace.package]")} f && /^version[ ]*=/{gsub(/[" ]/,"",$0); sub(/^version=/,"",$0); print; exit}' Cargo.toml)"
[ -n "$VERSION" ] || { echo "check-packaging.sh: cannot read the workspace version" >&2; exit 1; }

echo "== cargo package -p kubeclaw-proto =="
CARGO_TERM_COLOR=never cargo package -p kubeclaw-proto --allow-dirty 2>&1 | tee "$WORK/package.log"
# cargo only WARNS about missing description/license/repository; make that a failure.
if grep -q '^warning: manifest has no' "$WORK/package.log"; then
  echo "check-packaging.sh: kubeclaw-proto is missing package metadata" >&2; exit 1
fi
CRATE="$TARGET/package/kubeclaw-proto-$VERSION.crate"
[ -f "$CRATE" ] || { echo "check-packaging.sh: missing $CRATE" >&2; exit 1; }
tar -xzf "$CRATE" -C "$WORK"

mkdir -p "$WORK/consumer/src"
cat > "$WORK/consumer/Cargo.toml" <<TOML
[package]
name = "packaging-consumer"
version = "0.0.0"
edition = "2021"
publish = false

[workspace]

[dependencies]
kubeclaw-proto = { path = "../kubeclaw-proto-$VERSION", default-features = false }
TOML
cat > "$WORK/consumer/src/main.rs" <<'RS'
use kubeclaw_proto::channel::ChannelMsg;
use kubeclaw_proto::{prost, tonic};

fn main() {
    let msg = ChannelMsg::default();
    let _ = std::any::type_name::<tonic::Status>();
    assert_eq!(prost::Message::encoded_len(&msg), 0);
    println!("consumer ok");
}
RS
cp "$ROOT/rust-toolchain.toml" "$WORK/consumer/rust-toolchain.toml"   # build with the repo toolchain
cp "$ROOT/Cargo.lock" "$WORK/consumer/Cargo.lock"   # pin dependency versions to the workspace's

echo "== building the consumer against the packaged crate =="
export CARGO_TARGET_DIR="${PACKAGING_TARGET_DIR:-$ROOT/target/packaging-consumer}"
cargo run --manifest-path "$WORK/consumer/Cargo.toml" | grep -q '^consumer ok$'

echo "== default-features = false really drops jsonschema =="
TREE="$(cargo tree --manifest-path "$WORK/consumer/Cargo.toml" -e normal --prefix none)"   # set -e aborts if this fails
grep -q '^kubeclaw-proto ' <<<"$TREE" || { echo "check-packaging.sh: cargo tree output lacks kubeclaw-proto" >&2; exit 1; }
if grep -q '^jsonschema ' <<<"$TREE"; then
  echo "check-packaging.sh: jsonschema is still in the dependency tree" >&2; exit 1
fi
echo "packaging ok"
