//! The auth checks are a real guard: a server that accepts any bearer must fail C6-C10 and the purpose-fence
//! checks C15-C16 and C18 (it runs the named tool for a probe, a lifecycle and a task_event token).
mod common;

use common::*;
use kubeclaw_conformance_capability::{report::Status, run_capability_suite, SuiteConfig};
use std::{process::Stdio, time::Duration};
use tokio::process::Command;

#[tokio::test(flavor = "multi_thread")]
async fn any_token_server_fails_the_auth_checks() {
    let reserved = reserve_port();
    let port = reserved.port;
    let _child = Command::new(env!("CARGO_BIN_EXE_nonconforming-any-token-stub"))
        .env("KUBECLAW_HTTP_BIND", format!("127.0.0.1:{port}"))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn stub");
    for _ in 0..100 {
        if tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .is_ok()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let keys = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let report = run_capability_suite(SuiteConfig {
        url: format!("http://127.0.0.1:{port}/mcp"),
        audience: "echo".into(),
        ring: new_ring(),
        keys_listener: Some(keys),
        tool: Some(("echo".into(), serde_json::json!({}))),
        hook: None,
        wait: Duration::from_secs(10),
    })
    .await;
    let rendered = report.render();
    println!("{rendered}");
    assert_eq!(report.exit_code(), 1, "{rendered}");
    let get = |id: &str| report.results.iter().find(|r| r.id == id).unwrap();
    for id in ["C6", "C7", "C8", "C9", "C10", "C15", "C16", "C18"] {
        let r = get(id);
        assert_eq!(r.status, Status::Fail, "{id}: {rendered}");
        assert!(r.detail.contains("accepted"), "{id}: {}", r.detail);
    }
    for id in ["C1", "C3"] {
        assert_eq!(get(id).status, Status::Pass, "{id}: {rendered}");
    }
    assert_eq!(get("C13").status, Status::Skip, "{rendered}");
}
