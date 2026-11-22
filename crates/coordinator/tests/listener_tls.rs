//! #6/#11: optional TLS on the coordinator's gRPC (9000), blob (9001) and admin (9002) listeners, and the health
//! endpoints that ride on them. The gRPC and HTTP serving code is the same code `kubeclaw-coordinator` runs
//! (`net::ListenerTls`, `net::serve_maybe_tls`, tonic `tls_config` + `tonic_health`); the binary's own wiring of
//! env -> these is covered by the unit tests in `config.rs` and the e2e install.
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use argon2::Argon2;
use axum::extract::ConnectInfo;
use axum::routing::get;
use kubeclaw_broker::shutdown::Shutdown;
use kubeclaw_broker::{Catalog, KeyRing};
use kubeclaw_coordinator::net::{serve_maybe_tls, ListenerTls};
use kubeclaw_coordinator::{
    admin_router, AdminState, BlobState, ConnectionRegistry, LocalAuthenticator,
};
use kubeclaw_policy::SqlPolicyEngine;

fn install_ring() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

struct Material {
    _dir: tempfile::TempDir,
    cert: std::path::PathBuf,
    key: std::path::PathBuf,
    ca_pem: String,
}

/// A CA plus a leaf for `localhost`/127.0.0.1 signed by it, written to a temp dir.
fn material() -> Material {
    let mut ca_params = rcgen::CertificateParams::new(vec![]).unwrap();
    ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    ca_params
        .distinguished_name
        .push(rcgen::DnType::CommonName, "listener test CA");
    let ca_key = rcgen::KeyPair::generate().unwrap();
    let ca = ca_params.self_signed(&ca_key).unwrap();
    let leaf_key = rcgen::KeyPair::generate().unwrap();
    let leaf = rcgen::CertificateParams::new(vec!["localhost".to_string()])
        .unwrap()
        .signed_by(&leaf_key, &ca, &ca_key)
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let cert = dir.path().join("tls.crt");
    let key = dir.path().join("tls.key");
    std::fs::write(&cert, leaf.pem()).unwrap();
    std::fs::write(&key, leaf_key.serialize_pem()).unwrap();
    Material {
        _dir: dir,
        cert,
        key,
        ca_pem: ca.pem(),
    }
}

fn https_client(ca_pem: &str) -> reqwest::Client {
    reqwest::Client::builder()
        .add_root_certificate(reqwest::Certificate::from_pem(ca_pem.as_bytes()).unwrap())
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap()
}

async fn spawn_tls(router: axum::Router, m: &Material) -> SocketAddr {
    let tls = ListenerTls::load(&m.cert, &m.key).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (trigger, shutdown) = Shutdown::channel();
    std::mem::forget(trigger);
    tokio::spawn(serve_maybe_tls(
        listener,
        router,
        Duration::from_secs(10),
        shutdown,
        Some(tls.acceptor),
    ));
    addr
}

#[test]
fn load_refuses_missing_garbage_and_mismatched_material() {
    install_ring();
    let m = material();
    assert!(ListenerTls::load(&m.cert, &m.key).is_ok());
    assert!(ListenerTls::load(Path::new("/nonexistent/c.pem"), &m.key).is_err());
    assert!(ListenerTls::load(&m.cert, Path::new("/nonexistent/k.pem")).is_err());
    // A key file where the certificate should be: no certificate.
    assert!(ListenerTls::load(&m.key, &m.key).is_err());
    // A certificate where the key should be: no private key.
    assert!(ListenerTls::load(&m.cert, &m.cert).is_err());
    // A key that does not belong to the certificate.
    let other = material();
    assert!(ListenerTls::load(&m.cert, &other.key).is_err());
}

#[tokio::test]
async fn https_works_with_the_ca_refuses_plaintext_and_keeps_connect_info() {
    install_ring();
    let m = material();
    let router = axum::Router::new().route(
        "/who",
        get(|ConnectInfo(a): ConnectInfo<SocketAddr>| async move { a.ip().to_string() }),
    );
    let addr = spawn_tls(router, &m).await;

    let resp = https_client(&m.ca_pem)
        .get(format!("https://localhost:{}/who", addr.port()))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.text().await.unwrap(),
        "127.0.0.1",
        "ConnectInfo must survive the TLS path"
    );

    // Plaintext against the TLS port gets no HTTP answer.
    let plain = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap()
        .get(format!("http://{addr}/who"))
        .send()
        .await;
    assert!(plain.is_err(), "plaintext must be refused: {plain:?}");

    // A client that does not trust the CA is refused too.
    let untrusted = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap()
        .get(format!("https://localhost:{}/who", addr.port()))
        .send()
        .await;
    assert!(untrusted.is_err());
}

#[tokio::test]
async fn admin_and_blob_healthz_answer_ok_unauthenticated_over_tls() {
    install_ring();
    let m = material();
    let (pool, _c) = kubeclaw_test_support::fresh_db().await;
    let admin = Arc::new(AdminState::new(
        Arc::new(LocalAuthenticator::new(pool.clone())),
        Arc::new(SqlPolicyEngine::new(pool.clone())),
        pool.clone(),
        Arc::new(Catalog::default()),
        Arc::new(ConnectionRegistry::new()),
        KeyRing::generate("k1"),
        Arc::new(kubeclaw_coordinator::turn::control::TurnControl::default()),
        kubeclaw_coordinator::admin::ChannelVerifiers::all_for_tests(),
        kubeclaw_coordinator::admin::AgentLimits::default_for_tests(),
    ));
    let admin_addr = spawn_tls(admin_router(admin), &m).await;
    let blob_addr = spawn_tls(
        kubeclaw_coordinator::blob_router(Arc::new(BlobState::new(pool))),
        &m,
    )
    .await;
    let client = https_client(&m.ca_pem);
    for addr in [admin_addr, blob_addr] {
        let resp = client
            .get(format!("https://localhost:{}/healthz", addr.port()))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        assert_eq!(resp.text().await.unwrap(), "ok");
    }
}

/// Plaintext listeners serve /healthz too (the deployed default).
#[tokio::test]
async fn healthz_is_served_in_plaintext_when_tls_is_off() {
    let (pool, _c) = kubeclaw_test_support::fresh_db().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (trigger, shutdown) = Shutdown::channel();
    std::mem::forget(trigger);
    tokio::spawn(serve_maybe_tls(
        listener,
        kubeclaw_coordinator::blob_router(Arc::new(BlobState::new(pool))),
        Duration::from_secs(10),
        shutdown,
        None,
    ));
    let body = reqwest::get(format!("http://{addr}/healthz"))
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert_eq!(body, "ok");
}

mod grpc {
    use super::*;
    use tonic_health::pb::health_client::HealthClient;
    use tonic_health::pb::HealthCheckRequest;
    use tonic_health::ServingStatus;

    async fn spawn_grpc(tls: Option<&ListenerTls>) -> SocketAddr {
        let (mut reporter, service) = tonic_health::server::health_reporter();
        reporter
            .set_service_status("kubeclaw.channel.v1.ChannelService", ServingStatus::Serving)
            .await;
        let mut builder = tonic::transport::Server::builder();
        if let Some(t) = tls {
            builder = builder.tls_config(t.grpc.clone()).unwrap();
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(
            builder
                .add_service(service)
                .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)),
        );
        addr
    }

    async fn check(ch: tonic::transport::Channel) -> Result<i32, tonic::Status> {
        let mut c = HealthClient::new(ch);
        Ok(c.check(HealthCheckRequest {
            service: String::new(),
        })
        .await?
        .into_inner()
        .status)
    }

    #[tokio::test]
    async fn grpc_health_is_serving_over_tls_and_plaintext_is_refused() {
        install_ring();
        let m = material();
        let tls = ListenerTls::load(&m.cert, &m.key).unwrap();
        let addr = spawn_grpc(Some(&tls)).await;

        let client_tls = tonic::transport::ClientTlsConfig::new()
            .ca_certificate(tonic::transport::Certificate::from_pem(&m.ca_pem))
            .domain_name("localhost");
        let ch =
            tonic::transport::Channel::from_shared(format!("https://localhost:{}", addr.port()))
                .unwrap()
                .tls_config(client_tls)
                .unwrap()
                .connect()
                .await
                .expect("TLS connect");
        assert_eq!(check(ch).await.unwrap(), 1, "SERVING");

        let plain = tonic::transport::Channel::from_shared(format!("http://{addr}"))
            .unwrap()
            .connect_timeout(Duration::from_secs(5))
            .connect()
            .await;
        match plain {
            Err(_) => {}
            Ok(ch) => assert!(
                check(ch).await.is_err(),
                "plaintext RPC against a TLS port must fail"
            ),
        }
    }

    #[tokio::test]
    async fn grpc_health_is_serving_in_plaintext_when_tls_is_off() {
        let addr = spawn_grpc(None).await;
        let ch = tonic::transport::Channel::from_shared(format!("http://{addr}"))
            .unwrap()
            .connect()
            .await
            .unwrap();
        assert_eq!(check(ch).await.unwrap(), 1);
    }
}

/// `kubeclaw-admin` reaches a TLS admin listener only when told to trust its CA (`--ca-file`).
#[tokio::test]
async fn the_admin_cli_logs_in_over_tls_only_with_the_ca_file() {
    use argon2::password_hash::rand_core::OsRng;
    use argon2::password_hash::{PasswordHasher, SaltString};
    install_ring();
    let m = material();
    let (pool, _c) = kubeclaw_test_support::fresh_db().await;
    let hash = Argon2::default()
        .hash_password(b"alice password 123", &SaltString::generate(&mut OsRng))
        .unwrap()
        .to_string();
    sqlx::query(
        r#"INSERT INTO "user" (username, status, password_hash) VALUES ('alice', 'active', $1)"#,
    )
    .bind(&hash)
    .execute(&pool)
    .await
    .unwrap();
    let admin = Arc::new(AdminState::new(
        Arc::new(LocalAuthenticator::new(pool.clone())),
        Arc::new(SqlPolicyEngine::new(pool.clone())),
        pool,
        Arc::new(Catalog::default()),
        Arc::new(ConnectionRegistry::new()),
        KeyRing::generate("k1"),
        Arc::new(kubeclaw_coordinator::turn::control::TurnControl::default()),
        kubeclaw_coordinator::admin::ChannelVerifiers::all_for_tests(),
        kubeclaw_coordinator::admin::AgentLimits::default_for_tests(),
    ));
    let addr = spawn_tls(admin_router(admin), &m).await;
    let url = format!("https://localhost:{}", addr.port());
    let ca_path = m._dir.path().join("ca.pem");
    std::fs::write(&ca_path, &m.ca_pem).unwrap();

    fn run(url: String, ca: Option<std::path::PathBuf>) -> std::process::Output {
        use std::io::Write;
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_kubeclaw-admin"));
        cmd.args(["--url", &url]);
        if let Some(ca) = ca {
            cmd.arg("--ca-file").arg(ca);
        }
        cmd.args(["login", "--username", "alice", "--password-stdin"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let mut child = cmd.spawn().unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"alice password 123\n")
            .unwrap();
        child.wait_with_output().unwrap()
    }
    let (u, c) = (url.clone(), ca_path.clone());
    let with_ca = tokio::task::spawn_blocking(move || run(u, Some(c)))
        .await
        .unwrap();
    assert!(
        with_ca.status.success(),
        "login with the CA: {}",
        String::from_utf8_lossy(&with_ca.stderr)
    );
    assert!(!with_ca.stdout.is_empty(), "a session token is printed");
    let without = tokio::task::spawn_blocking(move || run(url, None))
        .await
        .unwrap();
    assert!(
        !without.status.success(),
        "without the CA the private-CA certificate must be refused"
    );
}
