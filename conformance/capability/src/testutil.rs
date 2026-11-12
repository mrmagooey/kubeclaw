use axum::{
    http::{HeaderMap, Method},
    response::IntoResponse,
    Router,
};
use std::sync::Arc;

/// (method, headers, parsed JSON body or Null) -> (status, extra headers, body).
pub type Handler = Arc<
    dyn Fn(&Method, &HeaderMap, serde_json::Value) -> (u16, Vec<(String, String)>, String)
        + Send
        + Sync,
>;

/// Serves `h` on every path of an ephemeral port; returns the `/mcp` URL.
pub async fn spawn_fake(h: Handler) -> String {
    let app = Router::new().fallback(move |m: Method, hd: HeaderMap, body: String| {
        let h = h.clone();
        async move {
            let v = serde_json::from_str(&body).unwrap_or(serde_json::Value::Null);
            let (status, hdrs, out) = h(&m, &hd, v);
            let mut resp = (axum::http::StatusCode::from_u16(status).unwrap(), out).into_response();
            for (k, val) in hdrs {
                resp.headers_mut().insert(
                    axum::http::HeaderName::try_from(k).unwrap(),
                    val.parse().unwrap(),
                );
            }
            resp
        }
    });
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    format!("http://127.0.0.1:{port}/mcp")
}
