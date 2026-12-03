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
    /// Applies pending migrations first (idempotent), so it works on a
    /// fresh database. Exit codes: 0 seeded (or, with `--if-missing`, the
    /// user already exists, holds the admin role and was left unchanged); 3 the
    /// user already exists (nothing changed); 1 any other error, including
    /// `--if-missing` finding a same-named user that is not an admin.
    ///
    /// `--admin-username` and exactly one of the two password flags below
    /// are required, with no default and no `env(..)` fallback, on
    /// purpose: an install must never come up with an unset or guessable
    /// admin password (spec §8).
    Seed {
        #[arg(long)]
        admin_username: String,
        /// Exit 0 instead of 3 when the admin already exists. The existing
        /// account (and its password) is never changed either way.
        #[arg(long)]
        if_missing: bool,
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
async fn main() {
    // Exit codes are part of the CLI contract (see `Command::Seed`), so map
    // the error here rather than letting `main` return it (always exit 1).
    if let Err(e) = run().await {
        if let Some(exists) = e.downcast_ref::<kubeclaw_store::AdminAlreadyExists>() {
            eprintln!("{exists}");
            std::process::exit(EXIT_ADMIN_EXISTS);
        }
        eprintln!("Error: {e:?}");
        std::process::exit(1);
    }
}

const EXIT_ADMIN_EXISTS: i32 = 3;

async fn run() -> anyhow::Result<()> {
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
            if_missing,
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
            kubeclaw_store::run_migrations(&pool).await?;
            match kubeclaw_store::seed_admin(&pool, &admin_username, &admin_password).await {
                Ok(principal) => println!("admin user seeded: {}", principal.0),
                Err(e) if if_missing && e.is::<kubeclaw_store::AdminAlreadyExists>() => {
                    // a same-named user that is not an admin must not read as "the admin exists"
                    let admin =
                        kubeclaw_store::verify_existing_admin(&pool, &admin_username).await?;
                    if !admin.has_password {
                        eprintln!(
                            "warning: admin user '{admin_username}' has no local password; it can only sign in through another identity"
                        );
                    }
                    println!("admin user '{admin_username}' already exists; not changed");
                }
                Err(e) => return Err(e),
            }
        }
    }

    Ok(())
}
