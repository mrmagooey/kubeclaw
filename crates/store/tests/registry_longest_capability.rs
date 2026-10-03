use kubeclaw_store::registry::{self, CapabilityManifest, Uses};
use testcontainers_modules::{postgres::Postgres, testcontainers::runners::AsyncRunner};

fn cap(name: &str) -> CapabilityManifest {
    CapabilityManifest {
        name: name.into(),
        image: format!("registry.example/{name}@sha256:{}", "0".repeat(64)),
        endpoint: format!("http://{name}:8080/mcp"),
        credentials: vec![],
        hooks: vec![],
        uses: Uses::default(),
    }
}

#[tokio::test]
async fn longest_registered_capability_picks_the_longest_registered_candidate() {
    let c = Postgres::default().start().await.expect("postgres");
    let port = c.get_host_port_ipv4(5432).await.unwrap();
    let pool = sqlx::PgPool::connect(&format!(
        "postgres://postgres:postgres@127.0.0.1:{port}/postgres"
    ))
    .await
    .unwrap();
    kubeclaw_store::run_migrations(&pool).await.unwrap();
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
