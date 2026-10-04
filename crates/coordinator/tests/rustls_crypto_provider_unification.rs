//! Gate-6 regression guard (2026-09-30 D3 broker-websocket gate): the
//! deployed coordinator crash-looped on a fresh cluster right after sqlx
//! migrations ran:
//!
//! ```text
//! thread 'main' panicked at .../rustls-0.23.44/src/crypto/mod.rs:249:14:
//! Could not automatically determine the process-level CryptoProvider ...
//! make sure exactly one of the 'aws-lc-rs' and 'ring' features is enabled.
//! ```
//!
//! Root cause: `crates/broker/Cargo.toml` promoted `rustls = "0.23"` and
//! `tokio-rustls = "0.26"` from dev-dependencies to *normal* dependencies
//! (D3 W13/W16, production WS-dialer TLS) without `default-features =
//! false`. Both crates default to the `aws_lc_rs` provider feature. Since
//! kubeclaw-coordinator depends on kubeclaw-broker, and sqlx's own
//! `runtime-tokio-rustls` feature already requests the `ring` provider
//! feature on the one workspace-wide `rustls` package, Cargo's feature
//! unification turned BOTH provider features on for the coordinator (and
//! broker) release binary -- something this workspace's own code never
//! does on purpose (see `crates/broker/src/websocket.rs`'s
//! `client_config_from_roots`, which deliberately avoids the ambiguous
//! bare `rustls::ClientConfig::builder()` for exactly this reason). The
//! panic itself is hit inside a dependency's own TLS setup (kube-client's
//! or sqlx's), not in any function this workspace defines directly, so no
//! amount of unit-testing our own call sites would catch it.
//!
//! This is why `cargo test --workspace` stayed green through the whole
//! regression: the test suite's Postgres (the `kubeclaw-test-support` fixture,
//! a local container) is reached over plaintext (no server cert, nothing requests TLS), so the
//! ambiguous provider lookup is simply never reached during `cargo test`.
//! The one thing that actually determines whether it CAN be reached is
//! the compiled feature set, so that's what this test checks directly --
//! mirroring `e2e/tests/install_render.rs`'s pattern of shelling out to
//! the real build tool rather than re-implementing its resolution logic.
//!
//! Deliberately checks `-e normal,build` (never `dev`): that is exactly
//! what `cargo build --release --bin kubeclaw-coordinator` (what
//! `crates/coordinator/Dockerfile` runs) links. Dev-dependencies (e.g.
//! `testcontainers`/`bollard` via `kubeclaw-test-support`, which also touch `hyper-rustls`) are
//! excluded on purpose -- a provider pulled in only for `cargo test` can
//! never reach the shipped binary.

use std::env;
use std::path::PathBuf;
use std::process::Command;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .canonicalize()
        .expect("repo root")
}

/// Cargo sets `CARGO` to the exact cargo binary running this test, which
/// sidesteps this host's own quirk (`cargo` is deliberately not on
/// `PATH` -- see the gap-closure common constraints) without hardcoding
/// `~/.cargo/bin/cargo`.
fn cargo_bin() -> PathBuf {
    env::var_os("CARGO")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("cargo"))
}

/// Runs `cargo tree -p <pkg> -e normal,build,features -i <provider>` and
/// reports whether `<provider>` reaches `<pkg>`'s release build at all.
/// `cargo tree -i` reports "absent" two different ways depending on
/// *why* the filter matched nothing, and both must be treated as
/// "absent" here:
/// - `<provider>` isn't in the dependency graph at all: non-zero exit,
///   "did not match any packages" on stderr.
/// - `<provider>` IS in the graph (resolved for some other package or
///   edge kind), but unreachable from `<pkg>` through the requested `-e`
///   edge kinds: **exit 0**, empty stdout, "warning: nothing to print"
///   on stderr. (Easy to get wrong: a bare `out.status.success()` check
///   misreads this as "present".)
///
/// Any other outcome (non-zero exit without that message, or zero exit
/// with non-empty stdout but no match) is a real failure -- a typo'd
/// package/provider name or cargo itself erroring -- and must not be
/// silently read as "absent".
fn provider_present(pkg: Option<&str>, provider: &str) -> bool {
    let scope_args: Vec<&str> = match pkg {
        Some(p) => vec!["-p", p],
        // `--workspace` resolves every member's normal/build feature
        // requests together, the same unification `cargo build
        // --workspace` / `cargo test --workspace` (this project's own
        // documented full gate, per docs/PROJECT-STATE.md) applies --
        // catches a provider re-entering through a workspace member that
        // no shipped `-p`-scoped binary depends on at all (e.g.
        // reference/channel-irc), which the per-package checks above
        // cannot see.
        None => vec!["--workspace"],
    };
    let scope_label = pkg.unwrap_or("--workspace");
    let out = Command::new(cargo_bin())
        .args(["tree"])
        .args(&scope_args)
        .args(["-e", "normal,build,features", "-i", provider, "--offline"])
        .current_dir(repo_root())
        .output()
        .expect("failed to spawn `cargo tree` -- is $CARGO set or cargo on PATH?");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    if out.status.success() {
        if !stdout.trim().is_empty() {
            return true;
        }
        assert!(
            stderr.contains("nothing to print"),
            "`cargo tree {scope_label} -i {provider}` exited 0 with empty stdout but \
             no \"nothing to print\" warning -- unexpected output, stderr: {stderr}"
        );
        return false;
    }
    assert!(
        stderr.contains("did not match any packages"),
        "`cargo tree {scope_label} -i {provider}` failed unexpectedly: {stderr}"
    );
    false
}

/// Asserts `pkg`'s release binary links exactly one rustls crypto
/// provider. Checks `ring` is present as a positive control first: sqlx's
/// `runtime-tokio-rustls` feature always requests it, so if that ever
/// comes back false, this check has stopped looking at a real build
/// (both providers absent would otherwise also satisfy a plain "not
/// both" assertion) and the result below would be vacuous.
fn assert_exactly_one_provider(pkg: &str) {
    let ring = provider_present(Some(pkg), "ring");
    let aws_lc_rs = provider_present(Some(pkg), "aws-lc-rs");
    assert!(
        ring,
        "expected {pkg}'s release build to link rustls's `ring` provider \
         (sqlx's runtime-tokio-rustls feature always requests it) -- it links \
         {ring_desc}, so this check is no longer exercising a real build",
        ring_desc = if aws_lc_rs {
            "aws-lc-rs instead"
        } else {
            "neither provider"
        }
    );
    assert!(
        !aws_lc_rs,
        "{pkg}'s release build links BOTH rustls crypto providers (ring and \
         aws-lc-rs) -- this is the D3/gate-6 regression: rustls's process-default \
         CryptoProvider lookup becomes ambiguous and panics the first time a \
         dependency (kube-client, sqlx) builds a bare rustls::ClientConfig at \
         startup. Check crates/broker/Cargo.toml's rustls/tokio-rustls \
         dependencies for `default-features = false` (with only the `ring` \
         provider feature) creeping back out."
    );
}

/// Companion to `assert_exactly_one_provider`, scoped to the whole
/// workspace rather than one shipped binary's `-p` closure. Catches the
/// case `assert_exactly_one_provider` structurally cannot: a workspace
/// member with its own unpinned default-`aws_lc_rs` `rustls`/
/// `tokio-rustls` dependency that no shipped `-p`-scoped binary depends
/// on at all (e.g. `reference/channel-irc`, pre-D3) still re-enters
/// `aws-lc-rs` on the single shared `rustls` package instance under
/// `cargo build --workspace` / `cargo test --workspace` -- this
/// project's own documented full gate (docs/PROJECT-STATE.md) -- even
/// though every individual `-p` build stays clean.
fn assert_workspace_has_no_aws_lc_rs() {
    let ring = provider_present(None, "ring");
    let aws_lc_rs = provider_present(None, "aws-lc-rs");
    assert!(
        ring,
        "expected the workspace's normal/build dependency graph to link rustls's \
         `ring` provider (sqlx's runtime-tokio-rustls feature always requests it) \
         -- it links {ring_desc}, so this check is no longer exercising a real \
         build",
        ring_desc = if aws_lc_rs {
            "aws-lc-rs instead"
        } else {
            "neither provider"
        }
    );
    assert!(
        !aws_lc_rs,
        "the workspace's normal/build dependency graph links BOTH rustls crypto \
         providers (ring and aws-lc-rs) under `cargo build/test --workspace` -- \
         some workspace member has an unpinned `rustls`/`tokio-rustls` dependency \
         still defaulting to `aws_lc_rs` (check reference/*/Cargo.toml and every \
         other member for `default-features = false` with only the `ring` \
         provider feature creeping back out)."
    );
}

#[test]
fn workspace_build_graph_has_exactly_one_rustls_crypto_provider() {
    assert_workspace_has_no_aws_lc_rs();
}

#[test]
fn coordinator_release_binary_links_exactly_one_rustls_crypto_provider() {
    assert_exactly_one_provider("kubeclaw-coordinator");
}

#[test]
fn broker_release_binary_links_exactly_one_rustls_crypto_provider() {
    assert_exactly_one_provider("kubeclaw-broker");
}
