#[tokio::main]
async fn main() {
    tracing_subscriber::fmt::init();
    let bind =
        std::env::var("KUBECLAW_FAKE_LLM_BIND").unwrap_or_else(|_| "0.0.0.0:8080".to_string());
    let listener = tokio::net::TcpListener::bind(&bind)
        .await
        .unwrap_or_else(|e| panic!("failed to bind {bind}: {e}"));
    tracing::info!(%bind, "fake-llm listening");
    axum::serve(listener, fake_llm::app()).await.unwrap();
}
