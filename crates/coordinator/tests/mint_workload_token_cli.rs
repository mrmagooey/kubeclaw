//! B11: `mint-workload-token --help` must point channel adapters at
//! `kubeclaw-admin channel-token mint` (the only path that enforces a
//! channel type's `allowed_entries`, since this offline subcommand opens
//! no database connection). No Postgres/testcontainers needed -- `--help`
//! exits before any of that, so this is a plain subprocess check, same
//! `CARGO_BIN_EXE_*` pattern `tests/admin_cli.rs` uses for `kubeclaw-admin`.

use std::process::Command;

#[test]
fn mint_workload_token_help_points_channel_adapters_at_channel_token_mint() {
    let output = Command::new(env!("CARGO_BIN_EXE_kubeclaw-coordinator"))
        .args(["mint-workload-token", "--help"])
        .output()
        .expect("run kubeclaw-coordinator mint-workload-token --help");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("channel-token mint"),
        "mint-workload-token --help must name kubeclaw-admin channel-token mint \
         as the enforced path for channel adapter tokens: {stdout}"
    );
}
