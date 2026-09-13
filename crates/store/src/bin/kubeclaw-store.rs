// crates/store/src/bin/kubeclaw-store.rs
use clap::{Parser, Subcommand};
use sqlx::postgres::PgPoolOptions;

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
    /// Both flags below are required and have no default and no `env(..)`
    /// fallback, on purpose: an install must never come up with an unset or
    /// guessable admin password (spec §8).
    Seed {
        #[arg(long)]
        admin_username: String,
        #[arg(long)]
        admin_password: String,
    },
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
            admin_password,
        } => {
            let principal =
                kubeclaw_store::seed_admin(&pool, &admin_username, &admin_password).await?;
            println!("admin user seeded: {}", principal.0);
        }
    }

    Ok(())
}
