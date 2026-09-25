use std::path::{Path, PathBuf};
use std::sync::Arc;

use kubeclaw_broker::proxy::{build_router, AppState, FileSecretStore};
use kubeclaw_broker::{Catalog, KeyRing};

/// Where the broker's signing/verification keys live. Hardcoded, not an env
/// var, for the same reason the bind address below is hardcoded: this file
/// holds the only plaintext private key in the system.
const KEYRING_PATH: &str = "/etc/kubeclaw/keyring.json";

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    if let Some(cmd) = args.next() {
        if cmd == "init-keyring" {
            let path = args
                .next()
                .ok_or_else(|| anyhow::anyhow!("usage: kubeclaw-broker init-keyring <path>"))?;
            return init_keyring(Path::new(&path));
        }
        anyhow::bail!("unknown subcommand: {cmd}");
    }

    let catalog_path = std::env::var("KUBECLAW_CATALOG_PATH")
        .unwrap_or_else(|_| "/etc/kubeclaw/catalog.json".to_string());
    let secrets_dir = std::env::var("KUBECLAW_SECRETS_DIR")
        .unwrap_or_else(|_| "/var/run/secrets/kubeclaw".to_string());

    let raw = std::fs::read_to_string(&catalog_path)
        .map_err(|e| anyhow::anyhow!("reading catalog at {catalog_path}: {e}"))?;
    let json: serde_json::Value = serde_json::from_str(&raw)?;
    let catalog = Catalog::from_json(&json)?;
    // ponytail: KUBECLAW_INTERNAL_RANGES/KUBERNETES_SERVICE_HOST wiring is
    // Task 4's job. Until then this only serves a Host-only catalog (empty
    // internal_ranges makes into_servable fail closed on any Range entry,
    // per validate_ranges) -- never a silent bypass of Ruling 1.
    let catalog = catalog.into_servable(&[], None)?;

    // Load, never generate — see the step's prose above for why a fallback
    // here would be worse than crashing.
    let keyring = KeyRing::load(Path::new(KEYRING_PATH)).map_err(|e| {
        anyhow::anyhow!(
            "loading keyring at {KEYRING_PATH}: {e} — run `kubeclaw-broker init-keyring {KEYRING_PATH}` \
             and mount it as a Secret at mode 0400, then restart"
        )
    })?;

    let state = Arc::new(AppState {
        catalog,
        keyring,
        secrets: Arc::new(FileSecretStore {
            base_dir: PathBuf::from(secrets_dir),
        }),
        http: reqwest::Client::builder().build()?,
    });

    let listener = tokio::net::TcpListener::bind("0.0.0.0:8443").await?;
    println!("kubeclaw-broker listening on 0.0.0.0:8443");
    axum::serve(listener, build_router(state)).await?;
    Ok(())
}

/// Operator entry point for producing the file `KEYRING_PATH` expects —
/// there is no other supported way to create one. Sets mode 0400
/// immediately after writing, so there is no window where the private
/// signing key sits in a more permissive file.
fn init_keyring(path: &Path) -> anyhow::Result<()> {
    let ring = KeyRing::generate("k1");
    let json = ring.to_json()?;
    std::fs::write(path, json)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o400))?;
    }
    println!(
        "wrote a fresh keyring (active kid \"k1\") to {}",
        path.display()
    );
    Ok(())
}
