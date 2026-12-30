//! `kubeclaw_store::sandbox` against a real Postgres: round trip, upsert, ordering, delete, and the table's CHECKs.

use kubeclaw_store::registry::RunAs;
use kubeclaw_store::sandbox::{delete, get, list, put, SandboxManifest, SandboxPutOutcome};

const DIGEST: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

fn sandbox(name: &str) -> SandboxManifest {
    SandboxManifest {
        name: name.to_string(),
        image: format!("ghcr.io/kubeclaw/box@sha256:{DIGEST}"),
        description: "a box".to_string(),
        commands: serde_json::json!({"mode": "allowlist", "allow": ["/bin/cat"]}),
        network: "none".to_string(),
        credentials: vec![],
        runtime_class: None,
        limits: serde_json::json!({"timeout_seconds": 60, "cpu": "1", "memory": "512Mi", "output_max_bytes": 262144, "work_mib": 256}),
        approval: "always".to_string(),
        warm: None,
        run_as: None,
        volumes: vec![],
        export: true,
    }
}

#[tokio::test]
async fn put_get_list_delete_round_trip() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let mut b = sandbox("b-box");
    b.credentials = vec!["github".to_string()];
    b.network = "broker".to_string();
    b.runtime_class = Some("gvisor".to_string());
    b.run_as = Some(RunAs { uid: 1000, gid: 2000 });
    assert_eq!(put(&pool, &b).await.unwrap(), SandboxPutOutcome::Created);
    assert_eq!(put(&pool, &sandbox("a-box")).await.unwrap(), SandboxPutOutcome::Created);

    assert_eq!(get(&pool, "b-box").await.unwrap().unwrap(), b);
    assert!(get(&pool, "missing").await.unwrap().is_none());
    let names: Vec<String> = list(&pool).await.unwrap().into_iter().map(|m| m.name).collect();
    assert_eq!(names, ["a-box", "b-box"], "ordered by name");

    assert!(delete(&pool, "a-box").await.unwrap());
    assert!(!delete(&pool, "a-box").await.unwrap(), "second delete finds nothing");
    assert_eq!(list(&pool).await.unwrap().len(), 1);
}

#[tokio::test]
async fn put_again_updates_and_replaces_every_field() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let mut m = sandbox("box");
    m.runtime_class = Some("gvisor".to_string());
    m.run_as = Some(RunAs { uid: 5, gid: 6 });
    assert_eq!(put(&pool, &m).await.unwrap(), SandboxPutOutcome::Created);
    let (created, u1): (chrono::DateTime<chrono::Utc>, chrono::DateTime<chrono::Utc>) =
        sqlx::query_as("SELECT created_at, updated_at FROM sandbox_manifest WHERE name = 'box'").fetch_one(&pool).await.unwrap();
    sqlx::query("SELECT pg_sleep(0.02)").execute(&pool).await.unwrap();

    let mut n = sandbox("box");
    n.description = "changed".to_string();
    n.approval = "never".to_string();
    assert_eq!(put(&pool, &n).await.unwrap(), SandboxPutOutcome::Updated);
    assert_eq!(get(&pool, "box").await.unwrap().unwrap(), n, "optional fields cleared too");
    let (c2, u2): (chrono::DateTime<chrono::Utc>, chrono::DateTime<chrono::Utc>) =
        sqlx::query_as("SELECT created_at, updated_at FROM sandbox_manifest WHERE name = 'box'").fetch_one(&pool).await.unwrap();
    assert_eq!(c2, created, "created_at is kept");
    assert!(u2 > u1, "updated_at moves strictly forward on update");
}

#[tokio::test]
async fn the_table_enforces_name_digest_network_and_approval() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    assert!(put(&pool, &sandbox("ok_1-x")).await.is_ok(), "positive control");
    for bad in ["", "-x", "_x", "UPPER", "has space", "dot.dot", &"a".repeat(41)] {
        assert!(put(&pool, &sandbox(bad)).await.is_err(), "name {bad:?}");
    }
    for image in ["box:e2e", "ghcr.io/x/y:latest", "ghcr.io/x/y", "x@sha256:", "x@sha256:abc"] {
        let mut m = sandbox("box");
        m.image = image.to_string();
        assert!(put(&pool, &m).await.is_err(), "image {image:?}");
    }
    let mut m = sandbox("box");
    m.network = "open".to_string();
    assert!(put(&pool, &m).await.is_err());
    let mut m = sandbox("box");
    m.approval = "sometimes".to_string();
    assert!(put(&pool, &m).await.is_err());
}

/// docs/specs/2026-12-30-v2-run-file-export.md 9: `export` defaults to true, is stored by column, and is omitted from the serialised
/// manifest while true.
#[tokio::test]
async fn export_false_round_trips_and_default_is_true() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let mut m = sandbox("box");
    assert!(m.export);
    put(&pool, &m).await.unwrap();
    assert!(get(&pool, "box").await.unwrap().unwrap().export);
    m.export = false;
    assert_eq!(put(&pool, &m).await.unwrap(), SandboxPutOutcome::Updated);
    assert!(!get(&pool, "box").await.unwrap().unwrap().export);
    let column: bool = sqlx::query_scalar("SELECT export FROM sandbox_manifest WHERE name = 'box'").fetch_one(&pool).await.unwrap();
    assert!(!column);
    assert_eq!(serde_json::to_value(&m).unwrap()["export"], false);
    m.export = true;
    assert!(serde_json::to_value(&m).unwrap().get("export").is_none(), "true is omitted: stored manifests serialise unchanged");
    let parsed: SandboxManifest = serde_json::from_value(serde_json::to_value(&m).unwrap()).unwrap();
    assert!(parsed.export, "a manifest without the key reads as true");
    put(&pool, &m).await.unwrap();
    assert!(get(&pool, "box").await.unwrap().unwrap().export);
}
