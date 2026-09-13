use conformance_tool::{run_tool, ToolOutcome, ToolRunRequest};
use serde_json::json;
use serial_test::serial;
use std::process::Command;
use std::time::Duration;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

fn docker_available() -> bool {
    Command::new("docker")
        .arg("info")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn build_image(dir: &str, tag: &str) {
    let status = Command::new("docker")
        .arg("build")
        .arg("-q")
        .arg("-t")
        .arg(tag)
        .arg(dir)
        .status()
        .expect("failed to invoke docker build");
    assert!(status.success(), "docker build failed for {dir}");
}

fn sample_invocation() -> serde_json::Value {
    json!({
        "tool": "http_get",
        "arguments": {"path": "/status"},
        "turn_id": "conformance-test-turn",
        "workspace": "/workspace"
    })
}

#[tokio::test]
#[serial]
async fn conforming_image_produces_valid_json_and_exits_zero() {
    if !docker_available() {
        eprintln!("skipping: docker daemon not reachable");
        return;
    }
    let mock = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_string("ok"))
        .mount(&mock)
        .await;
    // SAFETY: guarded by #[serial] — no other test in this file mutates
    // the environment while this one runs.
    unsafe { std::env::set_var("HTTP_GET_BASE_URL", mock.uri()) };

    build_image(
        "../../reference/tool-http-get",
        "kubeclaw/tool-http-get:conformance-test",
    );

    let req = ToolRunRequest {
        image: "kubeclaw/tool-http-get:conformance-test".to_string(),
        invocation: sample_invocation(),
        token: Some("test-token-value".to_string()),
        timeout: Duration::from_secs(15),
    };

    let outcome = run_tool(&req).await.expect("run_tool failed");
    unsafe { std::env::remove_var("HTTP_GET_BASE_URL") };

    match outcome {
        ToolOutcome::Conformant(v) => assert_eq!(v["isError"], false),
        other => panic!("expected Conformant, got {other:?}"),
    }
}

#[tokio::test]
#[serial]
async fn non_json_stdout_is_a_tool_error_with_stderr_tail() {
    if !docker_available() {
        eprintln!("skipping: docker daemon not reachable");
        return;
    }
    build_image(
        "tests/fixtures/nonjson-output",
        "kubeclaw/fixture-nonjson:conformance-test",
    );

    let req = ToolRunRequest {
        image: "kubeclaw/fixture-nonjson:conformance-test".to_string(),
        invocation: sample_invocation(),
        token: None,
        timeout: Duration::from_secs(10),
    };

    match run_tool(&req).await.expect("run_tool failed") {
        ToolOutcome::ToolError {
            exit_code,
            stderr_tail,
        } => {
            assert_eq!(exit_code, 0);
            assert!(stderr_tail.contains("emitting garbage"));
        }
        other => panic!("expected ToolError, got {other:?}"),
    }
}

#[tokio::test]
#[serial]
async fn nonzero_exit_is_a_tool_error_with_stderr_tail() {
    if !docker_available() {
        eprintln!("skipping: docker daemon not reachable");
        return;
    }
    build_image(
        "tests/fixtures/nonzero-exit",
        "kubeclaw/fixture-nonzero-exit:conformance-test",
    );

    let req = ToolRunRequest {
        image: "kubeclaw/fixture-nonzero-exit:conformance-test".to_string(),
        invocation: sample_invocation(),
        token: None,
        timeout: Duration::from_secs(10),
    };

    match run_tool(&req).await.expect("run_tool failed") {
        ToolOutcome::ToolError {
            exit_code,
            stderr_tail,
        } => {
            assert_eq!(exit_code, 7);
            assert!(stderr_tail.contains("deliberately failing"));
        }
        other => panic!("expected ToolError, got {other:?}"),
    }
}

#[tokio::test]
#[serial]
async fn image_exceeding_timeout_is_killed_and_reported() {
    if !docker_available() {
        eprintln!("skipping: docker daemon not reachable");
        return;
    }
    build_image(
        "tests/fixtures/slow",
        "kubeclaw/fixture-slow:conformance-test",
    );

    let req = ToolRunRequest {
        image: "kubeclaw/fixture-slow:conformance-test".to_string(),
        invocation: sample_invocation(),
        token: None,
        timeout: Duration::from_secs(2),
    };

    let outcome = run_tool(&req).await.expect("run_tool failed");
    assert!(matches!(outcome, ToolOutcome::Timeout));
}

#[tokio::test]
#[serial]
async fn schema_invalid_content_type_fails_conformance() {
    if !docker_available() {
        eprintln!("skipping: docker daemon not reachable");
        return;
    }
    build_image(
        "tests/fixtures/bad-schema",
        "kubeclaw/fixture-bad-schema:conformance-test",
    );

    let req = ToolRunRequest {
        image: "kubeclaw/fixture-bad-schema:conformance-test".to_string(),
        invocation: sample_invocation(),
        token: None,
        timeout: Duration::from_secs(10),
    };

    match run_tool(&req).await.expect("run_tool failed") {
        ToolOutcome::SchemaViolation(_) => {}
        other => panic!("expected SchemaViolation, got {other:?}"),
    }
}

#[tokio::test]
#[serial]
async fn missing_token_file_fails_cleanly_not_via_env() {
    if !docker_available() {
        eprintln!("skipping: docker daemon not reachable");
        return;
    }
    build_image(
        "../../reference/tool-http-get",
        "kubeclaw/tool-http-get:conformance-test",
    );

    // No token — proves the tool reads /var/run/kubeclaw/token as a FILE,
    // not some env var: with no file mounted, it must fail cleanly, not
    // hang, not panic, not silently treat itself as authorised.
    let req = ToolRunRequest {
        image: "kubeclaw/tool-http-get:conformance-test".to_string(),
        invocation: sample_invocation(),
        token: None,
        timeout: Duration::from_secs(10),
    };

    match run_tool(&req).await.expect("run_tool failed") {
        ToolOutcome::ToolError {
            exit_code,
            stderr_tail,
        } => {
            assert_ne!(exit_code, 0);
            assert!(stderr_tail.contains("/var/run/kubeclaw/token"));
        }
        other => panic!("expected ToolError, got {other:?}"),
    }
}
