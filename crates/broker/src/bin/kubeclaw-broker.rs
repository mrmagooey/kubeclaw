use std::path::{Path, PathBuf};
use std::sync::Arc;

use kubeclaw_broker::proxy::{build_router, AppState, FileSecretStore};
use kubeclaw_broker::{Catalog, KeyRing};

/// Where the broker's signing/verification keys live. Hardcoded, not an env
/// var, for the same reason the bind address below is hardcoded: this file
/// holds the only plaintext private key in the system.
const KEYRING_PATH: &str = "/etc/kubeclaw/keyring.json";

/// Parses `KUBECLAW_INTERNAL_RANGES` (comma-separated IPv4 CIDRs, e.g.
/// `"10.244.0.0/16,10.96.0.0/12"`). An unset or empty env var parses to an
/// empty `Vec` -- `Catalog::validate_ranges` is what turns "empty and a
/// Range entry exists" into a hard startup failure; this function's job is
/// only to parse whatever string it's given.
fn parse_internal_ranges(raw: &str) -> anyhow::Result<Vec<ipnet::Ipv4Net>> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            s.parse::<ipnet::Ipv4Net>().map_err(|e| {
                anyhow::anyhow!("KUBECLAW_INTERNAL_RANGES: '{s}' is not a valid IPv4 CIDR: {e}")
            })
        })
        .collect()
}

/// The broker's one and only outbound `reqwest::Client`, built the same way
/// in `main()` and in the `no_proxy` mutation test below so the test
/// exercises the real construction rather than a copy of it that could
/// drift out of sync.
fn build_http_client() -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        // Spec E14: never follow a redirect (an upstream inside an
        // approved range could otherwise redirect this secret-holding
        // process to an in-cluster address) and never trust proxy
        // environment variables (an HTTP_PROXY set in this process's env
        // would hand every request to that proxy instead of the address
        // that was actually checked). Both are one line on a builder this
        // feature already touches.
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
}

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

    let internal_ranges =
        parse_internal_ranges(&std::env::var("KUBECLAW_INTERNAL_RANGES").unwrap_or_default())?;
    // spec E6: the broker always denies its own API server address, read
    // from the well-known in-cluster env var -- not a setting an operator
    // configures separately.
    let api_server = std::env::var("KUBERNETES_SERVICE_HOST")
        .ok()
        .and_then(|s| s.parse::<std::net::Ipv4Addr>().ok());
    // Validated once here (fails closed before anything else happens if a
    // Range entry overlaps the deny-list or KUBECLAW_INTERNAL_RANGES is
    // missing) so the startup log below only ever names ranges that were
    // actually accepted -- never one printed just before the process goes
    // on to refuse to start over it. `into_servable` re-runs this same
    // check (it's the only way to get a `ServableCatalog` at all -- Ruling
    // 1 in catalog.rs -- so this doesn't weaken that guarantee, it's just
    // called once ahead of time for the log ordering).
    catalog.validate_ranges(&internal_ranges, api_server)?;

    // Spec E10: the broker has no RBAC to read its own NetworkPolicy, so it
    // logs each accepted range once at startup -- the one fact an operator
    // needs to compare against broker-egress by hand.
    for entry in &catalog.entries {
        if let kubeclaw_broker::Destination::Range { cidr, ports } = &entry.destination {
            println!(
                "kubeclaw-broker: accepted range for entry '{}': {cidr} ports={ports:?}",
                entry.id
            );
        }
    }

    let catalog = catalog.into_servable(&internal_ranges, api_server)?;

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
        http: build_http_client()?,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_string_parses_to_no_ranges() {
        assert_eq!(parse_internal_ranges("").unwrap(), vec![]);
    }

    #[test]
    fn parses_a_comma_separated_list() {
        let got = parse_internal_ranges("10.244.0.0/16, 10.96.0.0/12").unwrap();
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].to_string(), "10.244.0.0/16");
        assert_eq!(got[1].to_string(), "10.96.0.0/12");
    }

    #[test]
    fn rejects_a_malformed_entry() {
        let err = parse_internal_ranges("not-a-cidr").unwrap_err();
        assert!(err.to_string().contains("not-a-cidr"));
    }

    /// `std::env::set_var`/`remove_var` are process-global, and Rust runs
    /// `#[test]`s in this binary concurrently by default. This is the only
    /// test in this module that touches an env var, but the lock (same
    /// idiom as `crates/coordinator/src/config.rs`) still guards against a
    /// future test added here racing it -- and its scope is the smallest
    /// this test can make it: held only across `set_var`/`build`/
    /// `remove_var`, released before the `.await`, since clippy correctly
    /// flags a `std::sync::MutexGuard` held across an await point as a
    /// stall-everyone-else hazard (and it isn't needed there: once the
    /// client is built with `.no_proxy()`, its later request behavior
    /// doesn't depend on `HTTP_PROXY` still being set).
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Spec E14, `no_proxy` half: `HTTP_PROXY` in the broker's environment
    /// must never redirect an outbound request to that proxy -- the
    /// address that gets dialed must be the one the broker itself checked
    /// against the deny-list, not whatever a proxy env var names. Proof:
    /// point `HTTP_PROXY` at an address nothing listens on (so a request
    /// that *did* honor it would fail to connect), then confirm a request
    /// to a real local server still succeeds -- which is only possible if
    /// the bogus proxy was never dialed.
    #[tokio::test]
    async fn no_proxy_ignores_http_proxy_env_var() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let app = axum::Router::new().fallback(|| async { "ok" });
        tokio::spawn(async move {
            let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
            axum::serve(listener, app.into_make_service())
                .await
                .unwrap();
        });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        let client = {
            let _guard = ENV_LOCK.lock().unwrap();
            // Port 1 on loopback: nothing listens there, so honoring this
            // proxy would fail the request outright.
            std::env::set_var("HTTP_PROXY", "http://127.0.0.1:1");
            let client = build_http_client().unwrap();
            std::env::remove_var("HTTP_PROXY");
            client
            // `_guard` drops here, before the `.await` below.
        };
        let resp = client.get(format!("http://{addr}/")).send().await;

        let resp =
            resp.expect("request must succeed -- it must never have gone via the bogus HTTP_PROXY");
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
    }
}
