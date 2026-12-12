//! The registry generation (HA R5): every registry writer bumps it in its own transaction and notifies `kc_registry`.

use kubeclaw_store::registry::{
    self, put_channel, put_channel_instance, put_tool_guarded, CapabilityManifest, ChannelManifest,
    PutToolError, ToolManifest,
};
use kubeclaw_store::registry_generation::{self, current, CHANNEL};
use kubeclaw_store::volume::VolumeDecl;
use kubeclaw_store::GroupPolicy;
use sqlx::PgPool;

const DIGEST: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

fn a_tool(name: &str, volumes: Vec<VolumeDecl>) -> ToolManifest {
    ToolManifest {
        requires_approval: false,
        parallel_safe: false,
        user_services: false,
        uses: Default::default(),
        name: name.to_string(),
        image: format!("ghcr.io/kubeclaw/{name}@sha256:{DIGEST}"),
        description: "a test tool".to_string(),
        args_json_schema: serde_json::json!({}),
        credentials: vec![],
        resources: serde_json::json!({}),
        timeout_seconds: 30,
        needs_workspace: false,
        identity_claims: None,
        background: None,
        scratch_mib: None,
        run_as: None,
        shm_mib: None,
        exec: None,
        volumes,
    }
}

fn a_capability(name: &str) -> CapabilityManifest {
    CapabilityManifest {
        tools: None,
        upstream: None,
        parallel_tools: Vec::new(),
        approval_tools: Vec::new(),
        uses: Default::default(),
        name: name.to_string(),
        image: format!("ghcr.io/kubeclaw/{name}@sha256:{DIGEST}"),
        endpoint: "http://cap.test/mcp".to_string(),
        credentials: vec![],
        user_credentials: Vec::new(),
        hooks: vec![],
        hook_config: Default::default(),
        identity_claims: None,
        workload: None,
    }
}

fn a_channel(type_: &str) -> ChannelManifest {
    ChannelManifest {
        type_: type_.to_string(),
        image: Some(format!(
            "ghcr.io/kubeclaw/kubeclaw-channel-{type_}@sha256:{DIGEST}"
        )),
        credential_mode: "brokered".to_string(),
        verification: "none".to_string(),
        features: None,
        allowed_entries: vec![],
        verification_config: None,
    }
}

async fn put_instance(pool: &PgPool, id: &str) {
    put_channel_instance(
        pool,
        id,
        "chan",
        &serde_json::json!({}),
        None,
        None,
        None,
        None,
        None,
        GroupPolicy::DmOnly,
        &Default::default(),
        None,
    )
    .await
    .unwrap();
}

/// Runs `step` and asserts the generation moved by exactly `delta`.
async fn moves(pool: &PgPool, what: &str, delta: i64, step: impl std::future::Future<Output = ()>) {
    let before = current(pool).await.unwrap();
    step.await;
    let after = current(pool).await.unwrap();
    assert_eq!(
        after - before,
        delta,
        "{what}: generation {before} -> {after}"
    );
}

#[tokio::test]
async fn every_registry_writer_bumps_the_generation() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    assert_eq!(current(&pool).await.unwrap(), 0);
    let p = &pool;

    moves(p, "put_tool", 1, async {
        registry::put_tool(p, &a_tool("t", vec![])).await.unwrap();
    })
    .await;
    moves(p, "put_tool again", 1, async {
        registry::put_tool(p, &a_tool("t", vec![])).await.unwrap();
    })
    .await;
    moves(p, "put_tool_guarded", 1, async {
        put_tool_guarded(p, &a_tool("t2", vec![]), true, &[])
            .await
            .unwrap();
    })
    .await;
    moves(p, "delete_tool", 1, async {
        assert!(registry::delete_tool(p, "t").await.unwrap());
    })
    .await;
    moves(p, "delete_tool absent", 0, async {
        assert!(!registry::delete_tool(p, "t").await.unwrap());
    })
    .await;

    moves(p, "put_capability", 1, async {
        registry::put_capability(p, &a_capability("c"))
            .await
            .unwrap();
    })
    .await;
    moves(p, "put_capability_with_principal", 1, async {
        registry::put_capability_with_principal(p, &a_capability("c"))
            .await
            .unwrap();
    })
    .await;
    moves(p, "delete_capability", 1, async {
        assert!(registry::delete_capability(p, "c").await.unwrap());
    })
    .await;
    moves(p, "delete_capability absent", 0, async {
        assert!(!registry::delete_capability(p, "c").await.unwrap());
    })
    .await;

    moves(p, "put_channel", 1, async {
        put_channel(p, &a_channel("chan")).await.unwrap();
    })
    .await;
    moves(p, "put_channel_instance create", 1, async {
        put_instance(p, "i1").await
    })
    .await;
    moves(p, "put_channel_instance update", 1, async {
        put_instance(p, "i1").await
    })
    .await;
    moves(p, "rotate", 1, async {
        assert!(registry::rotate_channel_instance_credential(p, "i1")
            .await
            .unwrap()
            .is_some());
    })
    .await;
    moves(p, "rotate absent", 0, async {
        assert!(registry::rotate_channel_instance_credential(p, "nope")
            .await
            .unwrap()
            .is_none());
    })
    .await;
    moves(p, "set_acks", 1, async {
        assert!(registry::set_acks(p, "i1", true).await.unwrap());
    })
    .await;
    moves(p, "set_acks absent", 0, async {
        assert!(!registry::set_acks(p, "nope", true).await.unwrap());
    })
    .await;
    moves(p, "set_acks_returning_previous", 1, async {
        assert_eq!(
            registry::set_acks_returning_previous(p, "i1", false)
                .await
                .unwrap(),
            Some(true)
        );
    })
    .await;
    moves(p, "set_acks_returning_previous absent", 0, async {
        assert_eq!(
            registry::set_acks_returning_previous(p, "nope", false)
                .await
                .unwrap(),
            None
        );
    })
    .await;
    moves(p, "delete_channel_instance", 1, async {
        assert!(registry::delete_channel_instance(p, "i1").await.unwrap());
    })
    .await;
    moves(p, "delete_channel_instance absent", 0, async {
        assert!(!registry::delete_channel_instance(p, "i1").await.unwrap());
    })
    .await;
    moves(p, "delete_channel", 1, async {
        assert!(registry::delete_channel(p, "chan").await.unwrap());
    })
    .await;
    moves(p, "delete_channel absent", 0, async {
        assert!(!registry::delete_channel(p, "chan").await.unwrap());
    })
    .await;

    moves(p, "ensure_api_channel first", 1, async {
        registry::ensure_api_channel(p).await.unwrap();
    })
    .await;
    moves(p, "ensure_api_channel again inserts nothing", 0, async {
        registry::ensure_api_channel(p).await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn a_failed_writer_leaves_the_generation_unchanged() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let before = current(&pool).await.unwrap();
    let decl = VolumeDecl {
        class: "nope".into(),
        path: "/data".into(),
        read_only: None,
    };
    let r = put_tool_guarded(&pool, &a_tool("t", vec![decl]), true, &[]).await;
    assert!(matches!(r, Err(PutToolError::UnknownVolumeClass(_))));
    assert_eq!(current(&pool).await.unwrap(), before);
}

#[tokio::test]
async fn the_bump_and_the_row_commit_together() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("INSERT INTO channel_manifest (type, credential_mode, verification, allowed_entries) VALUES ('x', 'brokered', 'none', '{}')")
        .execute(&mut *tx)
        .await
        .unwrap();
    let new = registry_generation::bump(&mut tx).await.unwrap();
    assert_eq!(
        current(&pool).await.unwrap(),
        0,
        "another connection still sees the old value"
    );
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM channel_manifest WHERE type = 'x'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(rows, 0);
    tx.commit().await.unwrap();
    assert_eq!(current(&pool).await.unwrap(), new);
    assert_eq!(new, 1);
}

#[tokio::test]
async fn a_notify_is_delivered_on_commit_with_the_new_value() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let mut listener = sqlx::postgres::PgListener::connect_with(&pool)
        .await
        .unwrap();
    listener.listen(CHANNEL).await.unwrap();
    let mut tx = pool.begin().await.unwrap();
    registry_generation::bump(&mut tx).await.unwrap();
    // Nothing is delivered before the commit.
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(300), listener.recv())
            .await
            .is_err(),
        "a notification arrived before commit"
    );
    tx.commit().await.unwrap();
    let n = tokio::time::timeout(std::time::Duration::from_secs(10), listener.recv())
        .await
        .expect("notification within the deadline")
        .unwrap();
    assert_eq!(n.channel(), "kc_registry");
    assert_eq!(n.payload(), "1");
}

/// Source scan: every `pub async fn` of `registry.rs` that writes one of the registry tables bumps the generation.
#[test]
fn registry_writers_bump() {
    let src = include_str!("../src/registry.rs");
    let tables = [
        "tool_manifest",
        "capability_manifest",
        "channel_manifest",
        "channel_instance",
    ];
    let mut starts: Vec<usize> = src.match_indices("pub async fn ").map(|(i, _)| i).collect();
    starts.push(src.len());
    let mut checked = 0;
    for w in starts.windows(2) {
        let body = &src[w[0]..w[1]];
        let name = body["pub async fn ".len()..]
            .split(['(', '<'])
            .next()
            .unwrap();
        let writes = tables.iter().any(|t| {
            ["INSERT INTO", "UPDATE", "DELETE FROM"]
                .iter()
                .any(|v| body.contains(&format!("{v} {t}")))
        });
        if writes {
            checked += 1;
            assert!(
                body.contains("registry_generation::bump"),
                "registry.rs `{name}` writes a registry table but never calls registry_generation::bump"
            );
        }
    }
    assert!(
        checked >= 10,
        "the scan found only {checked} writers; the pattern is stale"
    );
}
