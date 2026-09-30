//! Task 2 (docs/specs/2026-09-27-v2-attachments.md A2, A3, A4): the blob
//! upload server, exercised as a real in-process axum server against a
//! real Postgres.

use std::sync::Arc;

use kubeclaw_coordinator::{blob_router, BlobState};
use sha2::Digest;
use sqlx::PgPool;
use testcontainers_modules::{postgres::Postgres, testcontainers::runners::AsyncRunner};

async fn test_pool() -> (
    PgPool,
    testcontainers_modules::testcontainers::ContainerAsync<Postgres>,
) {
    let container = Postgres::default()
        .start()
        .await
        .expect("start postgres container");
    let port = container
        .get_host_port_ipv4(5432)
        .await
        .expect("mapped port");
    let url = format!("postgres://postgres:postgres@127.0.0.1:{port}/postgres");
    let pool = PgPool::connect(&url)
        .await
        .expect("connect to test postgres");
    kubeclaw_store::run_migrations(&pool)
        .await
        .expect("run migrations");
    (pool, container)
}

async fn insert_channel_with_credential(pool: &PgPool, id: &str, credential: &str) {
    let ty = format!("{id}-type");
    sqlx::query(
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features) \
         VALUES ($1, $2, 'brokered', 'none', '{}'::jsonb)",
    )
    .bind(&ty)
    .bind(format!("registry.example/chan@sha256:{}", "0".repeat(64)))
    .execute(pool)
    .await
    .expect("insert channel_manifest");
    sqlx::query(
        "INSERT INTO channel_instance (id, type, config, credential_ref) VALUES ($1, $2, '{}'::jsonb, $3)",
    )
    .bind(id)
    .bind(&ty)
    .bind(kubeclaw_store::registry::hash_credential(credential))
    .execute(pool)
    .await
    .expect("insert channel_instance");
}

/// Binds the blob router to an ephemeral local port and returns its
/// address, matching `crates/coordinator/tests/channel_service.rs`'s own
/// spawn-a-real-server pattern.
async fn spawn_blob_server(pool: PgPool) -> String {
    let state = Arc::new(BlobState::new(pool));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = blob_router(state);
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

#[tokio::test]
async fn upload_round_trip_computes_sha256_and_size_and_dedupes() {
    let (pool, _c) = test_pool().await;
    insert_channel_with_credential(&pool, "chan-up", "secret-up").await;
    let base = spawn_blob_server(pool).await;
    let client = reqwest::Client::new();

    let body = b"not really a png but fine for this test".to_vec();
    let expected_sha = format!("{:x}", sha2::Sha256::digest(&body));

    let resp = client
        .post(format!("{base}/v1/blobs"))
        .header("x-kubeclaw-instance", "chan-up")
        .header("authorization", "Bearer secret-up")
        .header("content-type", "image/png")
        .body(body.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::CREATED);
    let json: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(json["sha256"], expected_sha);
    assert_eq!(json["size"], body.len());
    assert_eq!(json["uri"], format!("blob:sha256:{expected_sha}"));

    // Re-upload the identical bytes -- dedupe (A3) must return the same ref.
    let resp2 = client
        .post(format!("{base}/v1/blobs"))
        .header("x-kubeclaw-instance", "chan-up")
        .header("authorization", "Bearer secret-up")
        .header("content-type", "image/png")
        .body(body)
        .send()
        .await
        .unwrap();
    let json2: serde_json::Value = resp2.json().await.unwrap();
    assert_eq!(json2, json);
}

#[tokio::test]
async fn oversized_upload_is_413_positive_control_just_under_succeeds() {
    let (pool, _c) = test_pool().await;
    insert_channel_with_credential(&pool, "chan-size", "secret-size").await;
    let base = spawn_blob_server(pool).await;
    let client = reqwest::Client::new();

    let too_big = vec![7u8; kubeclaw_coordinator::blob::MAX_ATTACHMENT_BYTES + 1];
    let resp = client
        .post(format!("{base}/v1/blobs"))
        .header("x-kubeclaw-instance", "chan-size")
        .header("authorization", "Bearer secret-size")
        .header("content-type", "image/png")
        .body(too_big)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::PAYLOAD_TOO_LARGE);

    let just_under = vec![7u8; kubeclaw_coordinator::blob::MAX_ATTACHMENT_BYTES - 1];
    let resp2 = client
        .post(format!("{base}/v1/blobs"))
        .header("x-kubeclaw-instance", "chan-size")
        .header("authorization", "Bearer secret-size")
        .header("content-type", "image/png")
        .body(just_under)
        .send()
        .await
        .unwrap();
    assert_eq!(resp2.status(), reqwest::StatusCode::CREATED);
}

#[tokio::test]
async fn a_disallowed_mime_is_415() {
    let (pool, _c) = test_pool().await;
    insert_channel_with_credential(&pool, "chan-mime", "secret-mime").await;
    let base = spawn_blob_server(pool).await;
    let client = reqwest::Client::new();

    let resp = client
        .post(format!("{base}/v1/blobs"))
        .header("x-kubeclaw-instance", "chan-mime")
        .header("authorization", "Bearer secret-mime")
        .header("content-type", "application/pdf")
        .body(b"whatever".to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::UNSUPPORTED_MEDIA_TYPE);
}

#[tokio::test]
async fn a_bad_credential_is_401_positive_control_the_real_one_succeeds() {
    let (pool, _c) = test_pool().await;
    insert_channel_with_credential(&pool, "chan-cred", "the-real-secret").await;
    let base = spawn_blob_server(pool).await;
    let client = reqwest::Client::new();

    let resp = client
        .post(format!("{base}/v1/blobs"))
        .header("x-kubeclaw-instance", "chan-cred")
        .header("authorization", "Bearer wrong-secret")
        .header("content-type", "image/png")
        .body(b"abc".to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);

    let resp_ok = client
        .post(format!("{base}/v1/blobs"))
        .header("x-kubeclaw-instance", "chan-cred")
        .header("authorization", "Bearer the-real-secret")
        .header("content-type", "image/png")
        .body(b"abc".to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(resp_ok.status(), reqwest::StatusCode::CREATED);
}
