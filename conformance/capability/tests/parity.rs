//! The suite's own MCP driver and the coordinator's HttpMcpClient must see the same tool list from
//! the same capability, so the suite is not testing a dialect production never speaks.
mod common;

use common::*;
use kubeclaw_conformance_capability::{keys::identity_token, list_tool_names, serve_keys};
use kubeclaw_coordinator::{CapabilityClient, HttpMcpClient};
use std::time::Duration;

#[tokio::test(flavor = "multi_thread")]
async fn suite_driver_and_coordinator_client_list_the_same_tools() {
    let ring = new_ring();
    let keys = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let keys_port = keys.local_addr().unwrap().port();
    tokio::spawn(serve_keys(keys, ring.clone()));
    let echo = spawn_echo(keys_port);
    let port = echo.port;
    let url = format!("http://127.0.0.1:{port}/mcp");

    // Wait for echo to come up (list_tool_names retries nothing).
    let mut ours = Err("not tried".to_string());
    for _ in 0..120 {
        ours = list_tool_names(&url, "echo", &ring).await;
        if ours.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let mut ours = ours.expect("suite driver list_tool_names");

    let client = HttpMcpClient::new(Duration::from_secs(30));
    let tools = client
        .list_tools(&url, &identity_token(&ring, "echo").unwrap())
        .await
        .expect("coordinator list_tools");
    let mut theirs: Vec<String> = tools.into_iter().map(|t| t.name).collect();
    ours.sort();
    theirs.sort();
    assert!(!ours.is_empty());
    assert_eq!(ours, theirs);
}
