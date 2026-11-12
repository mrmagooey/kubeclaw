//! `cargo run --example seed_signing_key` -- seeds the `broker-signing-key` Secret and brings up the broker and coordinator,
//! exactly as the first cluster test of a binary would (`support::adopt_or_bring_up`, the path `shared_ring()` takes).
//!
//! `gate.sh` runs this once, before its first cluster file, when the Secret does not exist yet: on a cluster fresh from
//! `cluster-up.sh` the broker and coordinator cannot become Available until the Secret exists, so the gate's readiness probe
//! would otherwise mark every cluster file NOT_READY. Idempotent: on a cluster whose running pods already hold the Secret's key
//! it adopts that key and changes nothing.
//!
//! An example rather than a `tests/*.rs` file so the gate never selects it as a test file.

#[path = "../tests/support/mod.rs"]
#[allow(dead_code, unused_imports)]
mod support;

fn main() -> anyhow::Result<()> {
    let (_ring, decision) = support::adopt_or_bring_up()?;
    println!("seed_signing_key: {decision:?}; broker and coordinator are up");
    Ok(())
}
