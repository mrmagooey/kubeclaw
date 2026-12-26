use kubeclaw_store::registry::{self, CapabilityManifest, Uses};

fn cap(name: &str) -> CapabilityManifest {
    CapabilityManifest {
        upstream: None,
        tools: None,
        approval_tools: Vec::new(),
        parallel_tools: Vec::new(),
        name: name.into(),
        image: format!("registry.example/{name}@sha256:{}", "0".repeat(64)),
        endpoint: format!("http://{name}:8080/mcp"),
        credentials: vec![],
        user_credentials: Vec::new(),
        hooks: vec![],
        hook_config: Default::default(),
        uses: Uses::default(),
        identity_claims: None,
        workload: None,
        tool_timeouts: Default::default(),
    }
}

#[tokio::test]
async fn longest_registered_capability_picks_the_longest_registered_candidate() {
    let (pool, _guard) = kubeclaw_test_support::fresh_db().await;
    for n in ["rag", "rag__deep"] {
        registry::put_capability(&pool, &cap(n)).await.unwrap();
    }
    let cands = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let got = |v: &[&str]| {
        let pool = pool.clone();
        let v = cands(v);
        async move {
            registry::longest_registered_capability(&pool, &v)
                .await
                .unwrap()
        }
    };
    assert_eq!(
        got(&["rag", "rag__deep"]).await.as_deref(),
        Some("rag__deep")
    );
    assert_eq!(got(&["rag", "nope"]).await.as_deref(), Some("rag"));
    assert_eq!(got(&["nope", "nada"]).await, None, "none registered");
    assert_eq!(got(&[]).await, None, "empty candidate list");
}
