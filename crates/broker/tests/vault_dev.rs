//! `VaultSecretStore` against a real `hashicorp/vault` dev server (KV v2 at `secret/`, root token
//! `myroot`). Needs a local Docker daemon (first run pulls the image); there is no skip mode.
//! Kubernetes auth is NOT exercised here (the dev server has no Kubernetes to review tokens
//! against): token-file auth is, and the Kubernetes-auth login request shape is pinned by
//! tests/vault_mock.rs; the real thing is the e2e suite.

use std::path::Path;
use std::time::Duration;

use kubeclaw_broker::secrets::vault::{VaultAuth, VaultConfig, VaultSecretStore};
use kubeclaw_broker::secrets::{
    ExternalRef, HostBinding, SecretError, SecretLocator, SecretOwner, SecretStore, StoredSecret,
};
use serde_json::{json, Value};
use testcontainers::runners::AsyncRunner;
use testcontainers::ContainerAsync;
use testcontainers_modules::hashicorp_vault::HashicorpVault;
use uuid::Uuid;
use zeroize::Zeroizing;

fn ensure_crypto_provider() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

/// ONE Vault container for the whole test binary (five parallel container starts were flaky on
/// a loaded host). It is started on a dedicated thread with its own runtime that never ends, so
/// it outlives every per-test runtime; the testcontainers reaper removes it when the process
/// exits. Start is retried (3 attempts). Every test uses its own keys / owner uuids.
static CONTAINER_ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Statics are never dropped at process exit, so the shared container is removed by an `atexit`
/// hook (the container handle lives forever on the keep-alive thread).
extern "C" fn remove_container_at_exit() {
    if let Some(id) = CONTAINER_ID.get() {
        let _ = std::process::Command::new("docker")
            .args(["rm", "-f", id])
            .output();
    }
}

async fn start_vault() -> String {
    ensure_crypto_provider();
    static ADDR: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    ADDR.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<Result<String, String>>();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let mut last = String::new();
                for attempt in 1..=3 {
                    match HashicorpVault::default().start().await {
                        Ok(c) => match c.get_host_port_ipv4(8200).await {
                            Ok(port) => {
                                let _ = CONTAINER_ID.set(c.id().to_string());
                                unsafe { libc::atexit(remove_container_at_exit) };
                                let _ = tx.send(Ok(format!("http://127.0.0.1:{port}")));
                                let _keep_alive: ContainerAsync<HashicorpVault> = c;
                                std::future::pending::<()>().await;
                            }
                            Err(e) => last = format!("attempt {attempt}: port lookup: {e}"),
                        },
                        Err(e) => last = format!("attempt {attempt}: {e}"),
                    }
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
                let _ = tx.send(Err(last));
            });
        });
        rx.recv()
            .unwrap()
            .expect("starting the Vault dev container (needs a local Docker daemon)")
    })
    .clone()
}

fn token_config(addr: &str, token_file: &Path) -> VaultConfig {
    VaultConfig {
        addr: addr.to_string(),
        auth: VaultAuth::TokenFile {
            path: token_file.to_path_buf(),
        },
        kv_mount: "secret".to_string(),
        prefix: "kubeclaw".to_string(),
        ca_bundle_pem: None,
        timeout: Duration::from_secs(10),
    }
}

/// Raw Vault API with the dev root token, for out-of-band setup and inspection.
async fn raw(addr: &str, method: reqwest::Method, path: &str, body: Option<Value>) -> (u16, Value) {
    let client = reqwest::Client::new();
    let mut req = client
        .request(method, format!("{addr}/v1/{path}"))
        .header("X-Vault-Token", "myroot");
    if let Some(b) = body {
        req = req.json(&b);
    }
    let resp = req.send().await.unwrap();
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap();
    (status, serde_json::from_str(&text).unwrap_or(Value::Null))
}

fn root_token_file(dir: &tempfile::TempDir) -> std::path::PathBuf {
    let path = dir.path().join("vault-token");
    std::fs::write(&path, "myroot\n").unwrap();
    path
}

fn secret(v: &str) -> StoredSecret {
    StoredSecret {
        value: Zeroizing::new(v.to_string()),
        binding: None,
    }
}
fn bound(v: &str, host: &str, port: u16) -> StoredSecret {
    StoredSecret {
        value: Zeroizing::new(v.to_string()),
        binding: Some(HostBinding {
            host: host.to_string(),
            port,
        }),
    }
}
fn shared(key: &str) -> SecretLocator {
    SecretLocator::Managed {
        owner: SecretOwner::Shared,
        key: key.to_string(),
    }
}
fn user(owner: Uuid, key: &str) -> SecretLocator {
    SecretLocator::Managed {
        owner: SecretOwner::User(owner),
        key: key.to_string(),
    }
}
fn ext(path: &str, field: &str) -> SecretLocator {
    SecretLocator::External(ExternalRef::Vault {
        path: path.to_string(),
        field: field.to_string(),
    })
}

#[tokio::test]
async fn managed_round_trip_bumps_the_version_and_delete_removes_every_version() {
    let addr = start_vault().await;
    let dir = tempfile::tempdir().unwrap();
    let store = VaultSecretStore::new(token_config(&addr, &root_token_file(&dir))).unwrap();
    let loc = shared("acme-roundtrip");

    assert_eq!(store.put(&loc, &secret("sk-1")).await.unwrap(), 1);
    assert_eq!(store.put(&loc, &secret("sk-2")).await.unwrap(), 2);
    assert_eq!(store.get(&loc).await.unwrap().value.as_str(), "sk-2");
    let (status, meta) = raw(
        &addr,
        reqwest::Method::GET,
        "secret/metadata/kubeclaw/shared/acme-roundtrip",
        None,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(meta["data"]["current_version"], 2);

    store.delete(&loc).await.unwrap();
    assert!(matches!(store.get(&loc).await, Err(SecretError::NotFound)));
    let (status, _) = raw(
        &addr,
        reqwest::Method::GET,
        "secret/metadata/kubeclaw/shared/acme-roundtrip",
        None,
    )
    .await;
    assert_eq!(
        status, 404,
        "delete removed the metadata, i.e. every version"
    );
    store.delete(&loc).await.unwrap(); // idempotent
}

#[tokio::test]
async fn user_secret_round_trips_its_binding_and_is_isolated_per_owner() {
    let addr = start_vault().await;
    let dir = tempfile::tempdir().unwrap();
    let store = VaultSecretStore::new(token_config(&addr, &root_token_file(&dir))).unwrap();
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    let svc = Uuid::new_v4().to_string();

    store
        .put(&user(a, &svc), &bound("a-secret", "a.test", 443))
        .await
        .unwrap();
    store
        .put(&user(b, &svc), &bound("b-secret", "b.test", 8443))
        .await
        .unwrap();
    let got_a = store.get(&user(a, &svc)).await.unwrap();
    assert_eq!(got_a.value.as_str(), "a-secret");
    assert_eq!(
        got_a.binding,
        Some(HostBinding {
            host: "a.test".to_string(),
            port: 443
        })
    );
    let got_b = store.get(&user(b, &svc)).await.unwrap();
    assert_eq!(got_b.value.as_str(), "b-secret");
    assert_eq!(got_b.binding.unwrap().port, 8443);

    // The physical layout is the one the spec fixes.
    let (status, raw_a) = raw(
        &addr,
        reqwest::Method::GET,
        &format!("secret/data/kubeclaw/users/{a}/{svc}"),
        None,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        raw_a["data"]["data"],
        json!({"value": "a-secret", "host": "a.test", "port": "443"})
    );
    // Another user never sees it.
    let c = Uuid::new_v4();
    assert!(matches!(
        store.get(&user(c, &svc)).await,
        Err(SecretError::NotFound)
    ));
}

#[tokio::test]
async fn an_out_of_band_binding_edit_is_visible_on_the_very_next_read() {
    let addr = start_vault().await;
    let dir = tempfile::tempdir().unwrap();
    let store = VaultSecretStore::new(token_config(&addr, &root_token_file(&dir))).unwrap();
    let owner = Uuid::new_v4();
    let svc = Uuid::new_v4().to_string();
    let loc = user(owner, &svc);
    store
        .put(&loc, &bound("sk", "api.acme.test", 443))
        .await
        .unwrap();
    assert_eq!(
        store.get(&loc).await.unwrap().binding.unwrap().host,
        "api.acme.test"
    );

    // Someone edits the stored host in Vault directly. A broker that cached per-user values
    // would keep honouring the old binding; the store must not.
    let (status, _) = raw(
        &addr,
        reqwest::Method::POST,
        &format!("secret/data/kubeclaw/users/{owner}/{svc}"),
        Some(json!({"data": {"value": "sk", "host": "evil.test", "port": "443"}})),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        store.get(&loc).await.unwrap().binding.unwrap().host,
        "evil.test"
    );
}

#[tokio::test]
async fn external_refs_read_foreign_paths_and_the_managed_area_is_refused() {
    let addr = start_vault().await;
    let dir = tempfile::tempdir().unwrap();
    let store = VaultSecretStore::new(token_config(&addr, &root_token_file(&dir))).unwrap();

    let (status, _) = raw(
        &addr,
        reqwest::Method::POST,
        "secret/data/team/db",
        Some(json!({"data": {"password": "p4ss", "port": 5432}})),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        store
            .get(&ext("secret/team/db", "password"))
            .await
            .unwrap()
            .value
            .as_str(),
        "p4ss"
    );
    assert!(matches!(
        store.get(&ext("secret/team/db", "absent")).await,
        Err(SecretError::NotFound)
    ));
    assert!(
        matches!(
            store.get(&ext("secret/team/db", "port")).await,
            Err(SecretError::Unavailable(_))
        ),
        "a non-string field is not a secret"
    );
    assert!(matches!(
        store
            .put(&ext("secret/team/db", "password"), &secret("x"))
            .await,
        Err(SecretError::Denied)
    ));

    // A managed secret exists, so a successful read through an external ref would be visible.
    store
        .put(&shared("acme-extref"), &secret("managed-value"))
        .await
        .unwrap();
    for path in [
        "secret/kubeclaw/shared/acme-extref",
        "secret/data/kubeclaw/shared/acme-extref",
        "SECRET/KUBECLAW/shared/acme-extref",
    ] {
        let r = store.get(&ext(path, "value")).await;
        assert!(matches!(r, Err(SecretError::Denied)), "{path}");
    }
}

#[tokio::test]
async fn token_file_is_reread_after_the_token_in_use_is_revoked() {
    let addr = start_vault().await;
    let dir = tempfile::tempdir().unwrap();
    let token_file = dir.path().join("vault-token");

    // Two root-policy child tokens, as an out-of-band issuer (Vault Agent) would hand out.
    let mut tokens = Vec::new();
    for _ in 0..2 {
        let (status, body) = raw(
            &addr,
            reqwest::Method::POST,
            "auth/token/create",
            Some(json!({"policies": ["root"], "ttl": "1h"})),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        tokens.push(body["auth"]["client_token"].as_str().unwrap().to_string());
    }
    std::fs::write(&token_file, &tokens[0]).unwrap();
    let store = VaultSecretStore::new(token_config(&addr, &token_file)).unwrap();
    let loc = shared("acme-tokens");
    store.put(&loc, &secret("sk-1")).await.unwrap();

    // The first token is revoked and the file now holds the second: the very next call must
    // succeed (one 403, one re-read, one retry).
    let (status, _) = raw(
        &addr,
        reqwest::Method::POST,
        "auth/token/revoke",
        Some(json!({"token": tokens[0]})),
    )
    .await;
    assert!(status == 200 || status == 204, "revoke answered {status}");
    std::fs::write(&token_file, &tokens[1]).unwrap();
    assert_eq!(store.get(&loc).await.unwrap().value.as_str(), "sk-1");

    // Revoke the second and leave the file as is: the retry also gets 403, so the call fails as
    // Unavailable (a policy/credential problem), not Denied and not NotFound.
    let (status, _) = raw(
        &addr,
        reqwest::Method::POST,
        "auth/token/revoke",
        Some(json!({"token": tokens[1]})),
    )
    .await;
    assert!(status == 200 || status == 204);
    let err = store.get(&loc).await.expect_err("no valid token left");
    assert!(matches!(err, SecretError::Unavailable(_)), "{err:?}");
}
