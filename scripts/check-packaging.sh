#!/usr/bin/env bash
# scripts/check-packaging.sh - integration test for the "packageable" claim of every publishable crate.
# Packages kubeclaw-proto, kubeclaw-capability-sdk, kubeclaw-channel-sdk, kubeclaw-conformance-channel and
# kubeclaw-conformance-capability in ONE `cargo package` run (cargo resolves the packaged set against a local
# overlay, so no registry holds any of them and nothing is uploaded), checks each crate's metadata, unpacks the
# .crate files and builds throwaway OUT-OF-WORKSPACE consumers against the unpacked crates: proto (with
# default-features = false), the capability SDK (core, `fetch`, `mint`), the channel SDK, and the capability
# conformance binary (proving it needs neither the broker nor the coordinator); `cargo test --no-run` of both unpacked SDK
# crates (their own tests must not reach outside the package); finally the way the docs tell consumers to depend on the crates:
# ONE consumer with git dependencies on kubeclaw-proto and both SDKs (`git = "file://<repo>"`, `rev` = HEAD, `cargo check`).
# A git dependency sees only COMMITTED files: uncommitted changes are not exercised by that last step (a dirty tree is noted).
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"
export PATH="$HOME/.cargo/bin:$PATH"
# cargo tree colours its (*) marker when CARGO_TERM_COLOR=always (hosted runners set it); the greps below need plain text.
export CARGO_TERM_COLOR=never
WORK="$(mktemp -d)"; trap 'rm -rf "$WORK"' EXIT
TARGET="${CARGO_TARGET_DIR:-$ROOT/target}"
CRATES=(kubeclaw-proto kubeclaw-capability-sdk kubeclaw-channel-sdk kubeclaw-conformance-channel kubeclaw-conformance-capability)
die() { echo "check-packaging.sh: $*" >&2; exit 1; }

VERSION="$(awk '/^\[/{f=($0=="[workspace.package]")} f && /^version[ ]*=/{gsub(/[" ]/,"",$0); sub(/^version=/,"",$0); print; exit}' Cargo.toml)"
[ -n "$VERSION" ] || die "cannot read the workspace version"

echo "== package metadata of every publishable crate =="
META="$(cargo metadata --no-deps --format-version 1)"
for c in "${CRATES[@]}"; do
  for field in description license repository rust_version; do
    v="$(jq -r --arg c "$c" --arg f "$field" '.packages[] | select(.name==$c) | .[$f] // empty' <<<"$META")"
    [ -n "$v" ] || die "$c has no '$field' in its manifest"
  done
done

echo "== cargo package (${CRATES[*]}) =="
PKG_ARGS=(); for c in "${CRATES[@]}"; do PKG_ARGS+=(-p "$c"); done
CARGO_TERM_COLOR=never cargo package "${PKG_ARGS[@]}" --allow-dirty 2>&1 | tee "$WORK/package.log"
# cargo only WARNS about missing description/license/repository; make that a failure.
if grep -q '^warning: manifest has no' "$WORK/package.log"; then
  die "a publishable crate is missing package metadata"
fi
for c in "${CRATES[@]}"; do
  [ -f "$TARGET/package/$c-$VERSION.crate" ] || die "missing $TARGET/package/$c-$VERSION.crate"
  tar -xzf "$TARGET/package/$c-$VERSION.crate" -C "$WORK"
done
U="$WORK"   # the unpacked crates: $U/<crate>-$VERSION

# make_patch CRATE...: a [patch.crates-io] section pointing each first-party crate at its unpacked directory
# (nothing is on a registry, so a packaged crate's versioned dependency on another one resolves through it).
make_patch() {
  [ "$#" -gt 0 ] || return 0
  echo "[patch.crates-io]"
  for c in "$@"; do echo "$c = { path = \"$U/$c-$VERSION\" }"; done
}

export CARGO_TARGET_DIR="${PACKAGING_TARGET_DIR:-$ROOT/target/packaging-consumer}"
# new_consumer NAME 'dependency lines' [PATCHED-CRATE...] -> $WORK/NAME with main.rs left to the caller
new_consumer() {
  local name="$1" deps="$2"; shift 2
  mkdir -p "$WORK/$name/src"
  printf '[package]\nname = "%s"\nversion = "0.0.0"\nedition = "2021"\npublish = false\n\n[workspace]\n\n[dependencies]\n%s\n\n%s\n' \
    "$name" "$deps" "$(make_patch "$@")" > "$WORK/$name/Cargo.toml"
  set -- "$name"
  cp "$ROOT/rust-toolchain.toml" "$WORK/$1/rust-toolchain.toml"   # build with the repo toolchain
  cp "$ROOT/Cargo.lock" "$WORK/$1/Cargo.lock"   # pin dependency versions to the workspace's
}
tree_of() { cargo tree --manifest-path "$WORK/$1/Cargo.toml" -e normal --prefix none; }   # set -e aborts if this fails

# ---- proto
new_consumer proto-consumer "kubeclaw-proto = { path = \"$U/kubeclaw-proto-$VERSION\", default-features = false }"
cat > "$WORK/proto-consumer/src/main.rs" <<'RS'
use kubeclaw_proto::channel::ChannelMsg;
use kubeclaw_proto::{prost, tonic};

fn main() {
    let msg = ChannelMsg::default();
    let _ = std::any::type_name::<tonic::Status>();
    assert_eq!(prost::Message::encoded_len(&msg), 0);
    println!("consumer ok");
}
RS
echo "== building the proto consumer against the packaged crate =="
cargo run --manifest-path "$WORK/proto-consumer/Cargo.toml" | grep -q '^consumer ok$'
echo "== default-features = false really drops jsonschema =="
TREE="$(tree_of proto-consumer)"
grep -q '^kubeclaw-proto ' <<<"$TREE" || die "cargo tree output lacks kubeclaw-proto"
if grep -q '^jsonschema ' <<<"$TREE"; then die "jsonschema is still in the dependency tree"; fi

# ---- capability SDK: core, then fetch, then mint
SDK="kubeclaw-capability-sdk = { path = \"$U/kubeclaw-capability-sdk-$VERSION\""
new_consumer sdk-core "$SDK }"
cat > "$WORK/sdk-core/src/main.rs" <<'RS'
use kubeclaw_capability_sdk::{bearer_token, VerifyingKeyRing};

fn main() {
    assert_eq!(bearer_token("Bearer abc"), Some("abc"));
    let ring = VerifyingKeyRing::from_public_keys([("k1".to_string(), [7u8; 32])]);
    assert!(ring.to_jwks().to_string().contains("k1"));
    assert!(ring.verify_identity("not.a.token", "aud").is_err());
    println!("consumer ok");
}
RS
echo "== capability SDK, core only: builds, no HTTP client and no signing crate =="
cargo run --manifest-path "$WORK/sdk-core/Cargo.toml" | grep -q '^consumer ok$'
TREE="$(tree_of sdk-core)"
grep -q '^kubeclaw-capability-sdk ' <<<"$TREE" || die "cargo tree output lacks kubeclaw-capability-sdk"
for dep in reqwest ed25519-dalek; do
  if grep -q "^$dep " <<<"$TREE"; then die "$dep is in the core capability SDK dependency tree"; fi
done

new_consumer sdk-fetch "$SDK, features = [\"fetch\"] }
reqwest = { version = \"0.12\", default-features = false, features = [\"rustls-tls\"] }"
cat > "$WORK/sdk-fetch/src/main.rs" <<'RS'
use kubeclaw_capability_sdk::KeyClient;

fn main() {
    let client = KeyClient::new(reqwest::Client::new(), "http://127.0.0.1:1");
    // the async API type-checks against the unpacked crate (a future is built and dropped, nothing runs)
    drop(client.verify_with_refresh("not.a.token", "aud"));
    println!("consumer ok");
}
RS
echo "== capability SDK with feature fetch =="
cargo run --manifest-path "$WORK/sdk-fetch/Cargo.toml" | grep -q '^consumer ok$'

new_consumer sdk-mint "$SDK, features = [\"mint\"] }"
cat > "$WORK/sdk-mint/src/main.rs" <<'RS'
use kubeclaw_capability_sdk::KeyRing;
use std::time::Duration;

fn main() {
    let ring = KeyRing::generate("k1");
    let token = ring
        .mint_identity("alice", "chan-1", "conv-1", "echo", Duration::from_secs(60))
        .unwrap();
    let claims = ring.verifying_only().verify_identity(&token, "echo").unwrap();
    assert_eq!(claims.principal, "alice");
    assert!(ring.verifying_only().verify_identity(&token, "other").is_err());
    println!("consumer ok");
}
RS
echo "== capability SDK with feature mint: verifies a minted token =="
cargo run --manifest-path "$WORK/sdk-mint/Cargo.toml" | grep -q '^consumer ok$'

# ---- channel SDK
new_consumer channel-sdk "kubeclaw-channel-sdk = { path = \"$U/kubeclaw-channel-sdk-$VERSION\" }
kubeclaw-proto = { path = \"$U/kubeclaw-proto-$VERSION\", default-features = false }" kubeclaw-proto
cat > "$WORK/channel-sdk/src/main.rs" <<'RS'
use kubeclaw_channel_sdk::{Backoff, ChannelLink, LinkConfig};
use kubeclaw_proto::channel::Register;
use std::time::Duration;

fn main() {
    let cfg = LinkConfig::new("http://127.0.0.1:1", "/nonexistent", Register::default())
        .backoff(Backoff::new(Duration::from_secs(30)));
    let (_link, _sender) = ChannelLink::new(cfg);
    println!("consumer ok");
}
RS
echo "== channel SDK: builds a LinkConfig, exactly one tonic =="
cargo run --manifest-path "$WORK/channel-sdk/Cargo.toml" | grep -q '^consumer ok$'
# `cargo tree --prefix none` repeats shared dependencies, so count distinct tonic versions.
V="$(cargo tree --manifest-path "$WORK/channel-sdk/Cargo.toml" -e normal --prefix none | grep '^tonic ' | sort -u | wc -l)"
[ "$V" = 1 ] || die "the channel SDK consumer resolves $V tonic versions, expected 1"

# ---- capability harness, from its unpacked crate
H="$U/kubeclaw-conformance-capability-$VERSION"
printf '\n%s\n' "$(make_patch kubeclaw-proto kubeclaw-capability-sdk)" >> "$H/Cargo.toml"
cp "$ROOT/rust-toolchain.toml" "$ROOT/Cargo.lock" "$H/"
echo "== capability conformance binary builds from its unpacked crate =="
cargo build --manifest-path "$H/Cargo.toml" --bin kubeclaw-conformance-capability
TREE="$(cargo tree --manifest-path "$H/Cargo.toml" -e normal --prefix none)"
for dep in kubeclaw-broker kubeclaw-coordinator; do
  if grep -q "^$dep " <<<"$TREE"; then die "the capability harness depends on $dep"; fi
done
# ---- the SDK crates' own tests compile from the unpacked .crate (nothing may reach outside the package, e.g. include_str! of docs)
for c in kubeclaw-capability-sdk kubeclaw-channel-sdk; do
  D="$U/$c-$VERSION"
  printf '\n%s\n' "$(make_patch kubeclaw-proto)" >> "$D/Cargo.toml"
  cp "$ROOT/rust-toolchain.toml" "$ROOT/Cargo.lock" "$D/"
  echo "== $c: its tests compile from the unpacked crate (cargo test --no-run --all-features) =="
  cargo test --manifest-path "$D/Cargo.toml" --all-features --no-run
done

# ---- the documented consumption path: git dependencies on proto + both SDK crates (workspace inheritance and the SDKs' path
# dependency on proto must resolve inside the checkout; one copy of proto and of tonic). The repo is cloned from file://, no network.
HEAD_SHA="$(git rev-parse HEAD)"
[ -z "$(git status --porcelain)" ] || echo "note: the working tree is dirty; the git-dependency consumer below checks the committed $HEAD_SHA, not your uncommitted changes"
GIT="git = \"file://$ROOT\", rev = \"$HEAD_SHA\""
new_consumer git-consumer "kubeclaw-proto = { $GIT, default-features = false }
kubeclaw-capability-sdk = { $GIT }
kubeclaw-channel-sdk = { $GIT }"
cat > "$WORK/git-consumer/src/main.rs" <<'RS'
use kubeclaw_capability_sdk::bearer_token;
use kubeclaw_channel_sdk::{ChannelLink, LinkConfig};
use kubeclaw_proto::channel::Register;

fn main() {
    assert_eq!(bearer_token("Bearer abc"), Some("abc"));
    let (_link, _sender) = ChannelLink::new(LinkConfig::new("http://127.0.0.1:1", "/nonexistent", Register::default()));
    println!("consumer ok");
}
RS
echo "== git-dependency consumer of kubeclaw-proto, kubeclaw-capability-sdk and kubeclaw-channel-sdk (rev $HEAD_SHA): cargo check =="
CARGO_NET_GIT_FETCH_WITH_CLI=true cargo check --manifest-path "$WORK/git-consumer/Cargo.toml"
TREE="$(CARGO_NET_GIT_FETCH_WITH_CLI=true tree_of git-consumer)"
for c in kubeclaw-proto kubeclaw-capability-sdk kubeclaw-channel-sdk; do
  grep -q "^$c " <<<"$TREE" || die "the git consumer's dependency tree lacks $c"
done
V="$(grep '^kubeclaw-proto ' <<<"$TREE" | sed 's/ (\*)$//' | sort -u | wc -l)"; [ "$V" = 1 ] || die "the git consumer resolves $V distinct kubeclaw-proto sources, expected 1"
V="$(grep '^tonic ' <<<"$TREE" | sed 's/ (\*)$//' | sort -u | wc -l)"; [ "$V" = 1 ] || die "the git consumer resolves $V tonic versions, expected 1"
echo "packaging ok"
