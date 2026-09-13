// crates/store/src/bin/kubeclaw-store.rs
use clap::{Args, Parser, Subcommand};
use sqlx::postgres::PgPoolOptions;
use std::io::Read;

#[derive(Parser)]
#[command(
    name = "kubeclaw-store",
    about = "Postgres schema management for KubeClaw"
)]
struct Cli {
    /// Postgres connection string.
    #[arg(long, env = "DATABASE_URL")]
    database_url: String,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Apply all pending migrations.
    Migrate,
    /// Create the local admin account.
    ///
    /// `--admin-username` and exactly one of the two password flags below
    /// are required, with no default and no `env(..)` fallback, on
    /// purpose: an install must never come up with an unset or guessable
    /// admin password (spec §8).
    Seed {
        #[arg(long)]
        admin_username: String,
        #[command(flatten)]
        password: AdminPassword,
    },
}

/// Exactly one of these two must be supplied -- enforced by the
/// `required(true)`/`multiple(false)` group below, at clap's argument-
/// parsing stage, not by an `if` in `main` that a future edit could loosen.
#[derive(Args)]
#[group(required = true, multiple = false)]
struct AdminPassword {
    /// Admin password, given directly on the command line.
    ///
    /// WARNING: this puts the plaintext password in the process argv,
    /// which is readable by other users on the host via `ps` or
    /// `/proc/<pid>/cmdline`, and visible in `kubectl describe pod` if this
    /// ever runs as a Job. Prefer `--admin-password-stdin` for automated or
    /// in-cluster use.
    #[arg(long)]
    admin_password: Option<String>,

    /// Read the admin password from stdin instead of argv (trimmed of a
    /// single trailing newline). The safe choice for automated or
    /// in-cluster use.
    #[arg(long)]
    admin_password_stdin: bool,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let pool = PgPoolOptions::new()
        .max_connections(5)
        .connect(&cli.database_url)
        .await?;

    match cli.command {
        Command::Migrate => {
            kubeclaw_store::run_migrations(&pool).await?;
            println!("migrations applied");
        }
        Command::Seed {
            admin_username,
            password,
        } => {
            let admin_password = if password.admin_password_stdin {
                let mut buf = String::new();
                std::io::stdin().read_to_string(&mut buf)?;
                buf.strip_suffix('\n').unwrap_or(&buf).to_string()
            } else {
                password
                    .admin_password
                    .expect("clap's required ArgGroup guarantees exactly one password source")
            };
            let principal =
                kubeclaw_store::seed_admin(&pool, &admin_username, &admin_password).await?;
            println!("admin user seeded: {}", principal.0);
        }
    }

    Ok(())
}
