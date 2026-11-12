//! Task 2 (docs/specs/2026-09-27-v2-attachments.md A2, A3, A4): the blob
//! upload server, exercised as a real in-process axum server against a
//! real Postgres.

use std::sync::Arc;

use kubeclaw_coordinator::{blob_router, BlobState};
use sha2::Digest;
use sqlx::PgPool;

async fn test_pool() -> (PgPool, kubeclaw_test_support::Guard) {
    kubeclaw_test_support::fresh_db().await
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
        .header("content-type", "application/zip")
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

#[tokio::test]
async fn get_returns_the_owners_bytes_with_the_four_security_headers() {
    let (pool, _c) = test_pool().await;
    insert_channel_with_credential(&pool, "chan-own", "secret-own").await;
    let png: &[u8] = &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 1, 2, 3, 4];
    let sha = format!("{:x}", sha2::Sha256::digest(png));
    kubeclaw_store::attachment::insert_blob(
        &pool,
        "chan-own",
        &sha,
        "image/png",
        png.len() as i64,
        png,
    )
    .await
    .unwrap();
    let base = spawn_blob_server(pool).await;
    let r = reqwest::Client::new()
        .get(format!("{base}/v1/blobs/{sha}"))
        .header("x-kubeclaw-instance", "chan-own")
        .header("authorization", "Bearer secret-own")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let h = r.headers().clone();
    assert_eq!(h["content-type"], "image/png");
    assert_eq!(h["content-disposition"], "attachment");
    assert_eq!(h["x-content-type-options"], "nosniff");
    assert_eq!(h["cache-control"], "private, no-store");
    assert_eq!(r.bytes().await.unwrap().as_ref(), png);
}

#[tokio::test]
async fn get_of_unknown_and_of_another_instances_blob_are_the_identical_empty_404() {
    let (pool, _c) = test_pool().await;
    insert_channel_with_credential(&pool, "chan-a", "secret-a").await;
    insert_channel_with_credential(&pool, "chan-b", "secret-b").await;
    let bytes: &[u8] = &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 9];
    let sha = format!("{:x}", sha2::Sha256::digest(bytes));
    kubeclaw_store::attachment::insert_blob(
        &pool,
        "chan-a",
        &sha,
        "image/png",
        bytes.len() as i64,
        bytes,
    )
    .await
    .unwrap();
    let base = spawn_blob_server(pool).await;
    let client = reqwest::Client::new();
    let get = |inst: &'static str, cred: &'static str, sha: String| {
        let client = client.clone();
        let base = base.clone();
        async move {
            client
                .get(format!("{base}/v1/blobs/{sha}"))
                .header("x-kubeclaw-instance", inst)
                .header("authorization", format!("Bearer {cred}"))
                .send()
                .await
                .unwrap()
        }
    };
    // Positive control: the owner gets it.
    assert_eq!(get("chan-a", "secret-a", sha.clone()).await.status(), 200);
    // The other instance (valid credential) gets the SAME 404 as for an unknown hash.
    let foreign = get("chan-b", "secret-b", sha.clone()).await;
    let unknown = get("chan-b", "secret-b", "d".repeat(64)).await;
    assert_eq!(
        (foreign.status().as_u16(), unknown.status().as_u16()),
        (404, 404)
    );
    let pairs = |r: &reqwest::Response| {
        let mut v: Vec<(String, Vec<u8>)> = r
            .headers()
            .iter()
            .filter(|(k, _)| k.as_str() != "date")
            .map(|(k, v)| (k.to_string(), v.as_bytes().to_vec()))
            .collect();
        v.sort();
        v
    };
    // A 64-char UPPERCASE hash is a malformed shape: the same empty 404.
    let upper = get("chan-b", "secret-b", "D".repeat(64)).await;
    assert_eq!(upper.status().as_u16(), 404);
    assert_eq!(
        pairs(&foreign),
        pairs(&unknown),
        "identical header names and values"
    );
    assert_eq!(pairs(&upper), pairs(&unknown));
    let (fb, ub, xb) = (
        foreign.bytes().await.unwrap(),
        unknown.bytes().await.unwrap(),
        upper.bytes().await.unwrap(),
    );
    assert!(fb.is_empty() && ub.is_empty() && xb.is_empty());
}

#[tokio::test]
async fn get_without_a_valid_credential_is_401_and_a_bad_hash_shape_is_404() {
    let (pool, _c) = test_pool().await;
    insert_channel_with_credential(&pool, "chan-auth", "secret-auth").await;
    let base = spawn_blob_server(pool).await;
    let client = reqwest::Client::new();
    let sha = "e".repeat(64);
    let no_cred = client
        .get(format!("{base}/v1/blobs/{sha}"))
        .header("x-kubeclaw-instance", "chan-auth")
        .send()
        .await
        .unwrap();
    assert_eq!(no_cred.status(), 401);
    let bad_cred = client
        .get(format!("{base}/v1/blobs/{sha}"))
        .header("x-kubeclaw-instance", "chan-auth")
        .header("authorization", "Bearer wrong")
        .send()
        .await
        .unwrap();
    assert_eq!(bad_cred.status(), 401);
    let no_instance = client
        .get(format!("{base}/v1/blobs/{sha}"))
        .header("authorization", "Bearer secret-auth")
        .send()
        .await
        .unwrap();
    assert_eq!(no_instance.status(), 401);
    // Positive control for the shape check: a well-formed unknown hash and a
    // malformed one are BOTH 404 with a valid credential (no format oracle).
    for path in [sha.as_str(), "not-a-hash", "ABCDEF"] {
        let r = client
            .get(format!("{base}/v1/blobs/{path}"))
            .header("x-kubeclaw-instance", "chan-auth")
            .header("authorization", "Bearer secret-auth")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 404, "{path}");
    }
}

#[tokio::test]
async fn get_of_an_existing_blob_with_a_wrong_or_foreign_credential_is_401_and_returns_no_bytes() {
    let (pool, _c) = test_pool().await;
    insert_channel_with_credential(&pool, "chan-a", "secret-a").await;
    insert_channel_with_credential(&pool, "chan-b", "secret-b").await;
    let bytes: &[u8] = &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 5];
    let sha = format!("{:x}", sha2::Sha256::digest(bytes));
    kubeclaw_store::attachment::insert_blob(
        &pool,
        "chan-a",
        &sha,
        "image/png",
        bytes.len() as i64,
        bytes,
    )
    .await
    .unwrap();
    let base = spawn_blob_server(pool).await;
    let client = reqwest::Client::new();
    let get = |inst: &'static str, cred: &'static str| {
        let (client, url) = (client.clone(), format!("{base}/v1/blobs/{sha}"));
        async move {
            client
                .get(url)
                .header("x-kubeclaw-instance", inst)
                .header("authorization", format!("Bearer {cred}"))
                .send()
                .await
                .unwrap()
        }
    };
    // The blob EXISTS and belongs to chan-a; each of these presents a credential that is not chan-a's.
    for (inst, cred) in [
        ("chan-a", "wrong"),
        ("chan-a", "secret-b"),
        ("chan-b", "secret-a"),
    ] {
        let r = get(inst, cred).await;
        assert_eq!(r.status(), 401, "{inst}/{cred}");
        let body = r.bytes().await.unwrap();
        assert!(
            body.len() < 100 && body.as_ref() != bytes,
            "no blob bytes on a refused request"
        );
    }
    // Positive control: the right credential returns exactly the bytes.
    let ok = get("chan-a", "secret-a").await;
    assert_eq!(ok.status(), 200);
    assert_eq!(ok.bytes().await.unwrap().as_ref(), bytes);
}

#[tokio::test]
async fn get_serves_an_unlisted_stored_mime_as_octet_stream_and_keeps_listed_ones() {
    let (pool, _c) = test_pool().await;
    insert_channel_with_credential(&pool, "chan-m", "secret-m").await;
    let mut shas = Vec::new();
    for (i, mime) in ["text/html", "audio/flac", "text/plain"]
        .into_iter()
        .enumerate()
    {
        let bytes = vec![i as u8 + 1; 4];
        let sha = format!("{:x}", sha2::Sha256::digest(&bytes));
        kubeclaw_store::attachment::insert_blob(&pool, "chan-m", &sha, mime, 4, &bytes)
            .await
            .unwrap();
        shas.push(sha);
    }
    let base = spawn_blob_server(pool).await;
    let mut got = Vec::new();
    for sha in &shas {
        let r = reqwest::Client::new()
            .get(format!("{base}/v1/blobs/{sha}"))
            .header("x-kubeclaw-instance", "chan-m")
            .header("authorization", "Bearer secret-m")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        got.push(r.headers()["content-type"].to_str().unwrap().to_string());
    }
    // html: not allowed -> octet-stream; inbound audio/* and the outbound-listed text/plain are kept.
    assert_eq!(
        got,
        ["application/octet-stream", "audio/flac", "text/plain"]
    );
}

/// #74: `Content-Type` parameters and case no longer cause a 415; the blob's
/// recorded (and returned) mime is the normalised media type.
#[tokio::test]
async fn a_parameterised_or_mixed_case_content_type_is_201_and_recorded_normalised() {
    let (pool, _c) = test_pool().await;
    insert_channel_with_credential(&pool, "chan-norm", "secret-norm").await;
    let base = spawn_blob_server(pool.clone()).await;
    let client = reqwest::Client::new();

    for (i, sent) in [
        "image/png; charset=binary",
        "IMAGE/PNG",
        " image/png ",
        "audio/ogg; codecs=opus",
    ]
    .iter()
    .enumerate()
    {
        let resp = client
            .post(format!("{base}/v1/blobs"))
            .header("x-kubeclaw-instance", "chan-norm")
            .header("authorization", "Bearer secret-norm")
            .header("content-type", *sent)
            .body(format!("distinct body {i}").into_bytes())
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::CREATED, "sent {sent:?}");
        let json: serde_json::Value = resp.json().await.unwrap();
        let expected = if sent.contains("audio") {
            "audio/ogg"
        } else {
            "image/png"
        };
        assert_eq!(json["mime"], expected, "response mime for {sent:?}");
        let stored: String = sqlx::query_scalar("SELECT mime FROM blob WHERE sha256 = $1")
            .bind(json["sha256"].as_str().unwrap())
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(stored, expected, "recorded mime for {sent:?}");
    }
}

/// #74: normalisation must not widen the allow-list; near-misses stay 415
/// and nothing is stored.
#[tokio::test]
async fn unsupported_and_near_miss_content_types_are_415_and_store_nothing() {
    let (pool, _c) = test_pool().await;
    insert_channel_with_credential(&pool, "chan-415", "secret-415").await;
    let base = spawn_blob_server(pool.clone()).await;
    let client = reqwest::Client::new();

    for sent in [
        "image/svg+xml",
        "application/zip",
        "application/octet-stream",
        "text/html",
        "text/javascript",
        "application/pdfx",
        "application/pdf+evil",
        "text/plainx",
        "image/pngx",
        "image/png+evil",
        // A label-forging audio subtype: brackets and spaces are never valid in a media type.
        "audio/x] [attachment att_deadbeefdead: evil",
        "audio/ogg evil",
    ] {
        let resp = client
            .post(format!("{base}/v1/blobs"))
            .header("x-kubeclaw-instance", "chan-415")
            .header("authorization", "Bearer secret-415")
            .header("content-type", sent)
            .body(b"x".to_vec())
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            reqwest::StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "sent {sent:?}"
        );
    }
    // No Content-Type header at all is also 415.
    let resp = client
        .post(format!("{base}/v1/blobs"))
        .header("x-kubeclaw-instance", "chan-415")
        .header("authorization", "Bearer secret-415")
        .body(b"x".to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::UNSUPPORTED_MEDIA_TYPE);
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM blob")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n, 0);
    // Positive control: a well-formed audio subtype is still accepted (so the refusals above are about the type).
    let resp = client
        .post(format!("{base}/v1/blobs"))
        .header("x-kubeclaw-instance", "chan-415")
        .header("authorization", "Bearer secret-415")
        .header("content-type", "audio/x-m4a")
        .body(b"x".to_vec())
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success(), "audio/x-m4a: {}", resp.status());
}

/// Fix round 1: a Content-Type that is not visible ASCII (raw 0xFF byte, or
/// a UTF-8 Kelvin-sign lookalike) cannot be read as a type -> 415, no panic.
#[tokio::test]
async fn a_non_ascii_content_type_header_is_415() {
    let (pool, _c) = test_pool().await;
    insert_channel_with_credential(&pool, "chan-na", "secret-na").await;
    let base = spawn_blob_server(pool).await;
    let client = reqwest::Client::new();
    for raw in [&b"image/png\xff"[..], "image/png\u{212A}".as_bytes()] {
        let resp = client
            .post(format!("{base}/v1/blobs"))
            .header("x-kubeclaw-instance", "chan-na")
            .header("authorization", "Bearer secret-na")
            .header(
                "content-type",
                reqwest::header::HeaderValue::from_bytes(raw).unwrap(),
            )
            .body(b"x".to_vec())
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            reqwest::StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "sent {raw:?}"
        );
    }
}

/// Fix round 1: a legacy row stored with a non-normalised mime is served
/// with the normalised Content-Type.
#[tokio::test]
async fn get_serves_a_legacy_non_normalised_stored_mime_normalised() {
    let (pool, _c) = test_pool().await;
    insert_channel_with_credential(&pool, "chan-leg", "secret-leg").await;
    let bytes = b"legacy".to_vec();
    let sha = format!("{:x}", sha2::Sha256::digest(&bytes));
    kubeclaw_store::attachment::insert_blob(
        &pool,
        "chan-leg",
        &sha,
        "IMAGE/PNG; charset=binary",
        6,
        &bytes,
    )
    .await
    .unwrap();
    let base = spawn_blob_server(pool).await;
    let r = reqwest::Client::new()
        .get(format!("{base}/v1/blobs/{sha}"))
        .header("x-kubeclaw-instance", "chan-leg")
        .header("authorization", "Bearer secret-leg")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()["content-type"], "image/png");
}

#[tokio::test]
async fn channel_prefixed_header_pair_works_for_upload_and_fetch_and_wins_over_the_legacy_pair() {
    let (pool, _c) = test_pool().await;
    insert_channel_with_credential(&pool, "chan-na", "secret-na").await;
    insert_channel_with_credential(&pool, "chan-nb", "secret-nb").await;
    let base = spawn_blob_server(pool).await;
    let client = reqwest::Client::new();
    let png: Vec<u8> = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 9];
    let upload = |inst: &'static str, cred: &'static str| {
        client
            .post(format!("{base}/v1/blobs"))
            .header("x-kubeclaw-channel-instance", inst)
            .header("x-kubeclaw-channel-credential", cred)
            .header("content-type", "image/png")
            .body(png.clone())
            .send()
    };
    // New pair: upload 201, fetch 200.
    let resp = upload("chan-na", "secret-na").await.unwrap();
    assert_eq!(resp.status(), 201);
    let sha = resp.json::<serde_json::Value>().await.unwrap()["sha256"]
        .as_str()
        .unwrap()
        .to_string();
    let fetch = client
        .get(format!("{base}/v1/blobs/{sha}"))
        .header("x-kubeclaw-channel-instance", "chan-na")
        .header("x-kubeclaw-channel-credential", "secret-na")
        .send()
        .await
        .unwrap();
    assert_eq!(fetch.status(), 200);
    // Mixed: instance A with the credential of B is 401 (upload and fetch).
    assert_eq!(upload("chan-na", "secret-nb").await.unwrap().status(), 401);
    let mixed = client
        .get(format!("{base}/v1/blobs/{sha}"))
        .header("x-kubeclaw-channel-instance", "chan-na")
        .header("x-kubeclaw-channel-credential", "secret-nb")
        .send()
        .await
        .unwrap();
    assert_eq!(mixed.status(), 401);
    // Legacy pair still works.
    let legacy = client
        .get(format!("{base}/v1/blobs/{sha}"))
        .header("x-kubeclaw-instance", "chan-na")
        .header("authorization", "Bearer secret-na")
        .send()
        .await
        .unwrap();
    assert_eq!(legacy.status(), 200);
    // Both pairs present: the new pair wins, so a wrong new credential is 401 even with a right legacy one.
    let both = client
        .get(format!("{base}/v1/blobs/{sha}"))
        .header("x-kubeclaw-channel-instance", "chan-na")
        .header("x-kubeclaw-channel-credential", "wrong")
        .header("x-kubeclaw-instance", "chan-na")
        .header("authorization", "Bearer secret-na")
        .send()
        .await
        .unwrap();
    assert_eq!(both.status(), 401);
    // A new-pair header with only half present never falls back to the legacy pair.
    let half = client
        .get(format!("{base}/v1/blobs/{sha}"))
        .header("x-kubeclaw-channel-instance", "chan-na")
        .header("x-kubeclaw-instance", "chan-na")
        .header("authorization", "Bearer secret-na")
        .send()
        .await
        .unwrap();
    assert_eq!(half.status(), 401);
}

#[tokio::test]
async fn a_present_but_incomplete_or_unparsable_channel_header_is_401_never_a_legacy_fallback() {
    let (pool, _c) = test_pool().await;
    insert_channel_with_credential(&pool, "chan-ha", "secret-ha").await;
    insert_channel_with_credential(&pool, "chan-hb", "secret-hb").await;
    let base = spawn_blob_server(pool).await;
    let client = reqwest::Client::new();
    let sha = "d".repeat(64);
    let url = format!("{base}/v1/blobs/{sha}");
    // Positive control: the legacy pair alone passes auth (unknown hash is the empty 404).
    let ok = client
        .get(&url)
        .header("x-kubeclaw-instance", "chan-ha")
        .header("authorization", "Bearer secret-ha")
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status(), 404);
    // Credential-only half pair, with a valid legacy pair alongside: 401.
    let half = client
        .get(&url)
        .header("x-kubeclaw-channel-credential", "secret-ha")
        .header("x-kubeclaw-instance", "chan-ha")
        .header("authorization", "Bearer secret-ha")
        .send()
        .await
        .unwrap();
    assert_eq!(half.status(), 401);
    // Both channel headers present but not visible ASCII, valid legacy pair alongside: 401.
    let bad = reqwest::header::HeaderValue::from_bytes(b"chan-\x80").unwrap();
    let unparsable = client
        .get(&url)
        .header("x-kubeclaw-channel-instance", bad.clone())
        .header("x-kubeclaw-channel-credential", bad)
        .header("x-kubeclaw-instance", "chan-ha")
        .header("authorization", "Bearer secret-ha")
        .send()
        .await
        .unwrap();
    assert_eq!(unparsable.status(), 401);
    // Legacy pair mixed across instances: instance A with the credential of B.
    let mixed = client
        .get(&url)
        .header("x-kubeclaw-instance", "chan-ha")
        .header("authorization", "Bearer secret-hb")
        .send()
        .await
        .unwrap();
    assert_eq!(mixed.status(), 401);
}

const EIGHT_DOCUMENTS: [&str; 8] = [
    "application/pdf",
    "text/plain",
    "text/markdown",
    "text/csv",
    "application/json",
    "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
    "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
    "application/vnd.openxmlformats-officedocument.presentationml.presentation",
];

/// G5a: each admitted document type uploads (201, normalised mime, no byte inspection) and downloads with the echoed type,
/// `attachment` disposition and `nosniff`. Bytes that are not the declared format are stored as declared (no sniffing).
#[tokio::test]
async fn every_admitted_document_type_uploads_and_downloads_with_safe_headers() {
    let (pool, _c) = test_pool().await;
    insert_channel_with_credential(&pool, "chan-doc", "secret-doc").await;
    let base = spawn_blob_server(pool.clone()).await;
    let client = reqwest::Client::new();

    for (i, mime) in EIGHT_DOCUMENTS.iter().enumerate() {
        let body = format!("not really a {mime} {i}").into_bytes();
        let resp = client
            .post(format!("{base}/v1/blobs"))
            .header("x-kubeclaw-instance", "chan-doc")
            .header("authorization", "Bearer secret-doc")
            .header(
                "content-type",
                format!("{}; charset=utf-8", mime.to_uppercase()),
            )
            .body(body.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::CREATED, "upload {mime}");
        let json: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(json["mime"], *mime, "normalised mime for {mime}");
        let sha = json["sha256"].as_str().unwrap().to_string();

        let got = client
            .get(format!("{base}/v1/blobs/{sha}"))
            .header("x-kubeclaw-instance", "chan-doc")
            .header("authorization", "Bearer secret-doc")
            .send()
            .await
            .unwrap();
        assert_eq!(got.status(), 200, "download {mime}");
        let h = got.headers().clone();
        assert_eq!(h["content-type"], *mime);
        assert_eq!(h["content-disposition"], "attachment");
        assert_eq!(h["x-content-type-options"], "nosniff");
        assert_eq!(got.bytes().await.unwrap().as_ref(), body.as_slice());
    }
}

/// G5a positive control for the 415 list above: the active-content types are refused and nothing is stored, while the PDF
/// next to them is accepted.
#[tokio::test]
async fn active_content_types_stay_415_next_to_an_accepted_pdf() {
    let (pool, _c) = test_pool().await;
    insert_channel_with_credential(&pool, "chan-act", "secret-act").await;
    let base = spawn_blob_server(pool.clone()).await;
    let client = reqwest::Client::new();
    let post = |ct: &'static str| {
        client
            .post(format!("{base}/v1/blobs"))
            .header("x-kubeclaw-instance", "chan-act")
            .header("authorization", "Bearer secret-act")
            .header("content-type", ct)
            .body(b"%PDF-1.7".to_vec())
            .send()
    };
    for refused in [
        "text/html",
        "image/svg+xml",
        "application/zip",
        "application/octet-stream",
        "text/javascript",
    ] {
        assert_eq!(
            post(refused).await.unwrap().status(),
            reqwest::StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "{refused}"
        );
    }
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM blob")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n, 0, "a refused upload stores nothing");
    assert_eq!(
        post("application/pdf").await.unwrap().status(),
        reqwest::StatusCode::CREATED
    );
}
