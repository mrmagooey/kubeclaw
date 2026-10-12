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
        ToolOutcome::Conformant(v) => {
            assert_eq!(v["isError"], false);
            // isError == false alone would also be satisfied by a
            // successful-but-empty result — assert the echoed body content
            // too, so the happy path proves the tool actually fetched
            // something from the mock server, not just that it exited
            // cleanly.
            assert_eq!(v["content"][0]["text"], "ok");
        }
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
        // 30s: pure harness overhead (docker spawn + a two-line shell echo)
        // with no semantic connection to what this test asserts — unlike
        // the dedicated timeout test below, tightness here isn't the point.
        timeout: Duration::from_secs(30),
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
async fn only_base_url_env_vars_reach_the_container() {
    if !docker_available() {
        eprintln!("skipping: docker daemon not reachable");
        return;
    }
    build_image(
        "tests/fixtures/env-echo",
        "kubeclaw/fixture-env-echo:conformance-test",
    );

    // SAFETY: guarded by #[serial] — no other test in this file mutates
    // the environment while this one runs.
    unsafe {
        std::env::set_var("HTTP_GET_BASE_URL", "http://example.invalid");
        std::env::set_var("KUBECLAW_CONFORMANCE_TEST_UNRELATED_VAR", "must-not-leak");
    }

    let req = ToolRunRequest {
        image: "kubeclaw/fixture-env-echo:conformance-test".to_string(),
        invocation: sample_invocation(),
        token: None,
        timeout: Duration::from_secs(30),
    };

    let outcome = run_tool(&req).await.expect("run_tool failed");

    unsafe {
        std::env::remove_var("HTTP_GET_BASE_URL");
        std::env::remove_var("KUBECLAW_CONFORMANCE_TEST_UNRELATED_VAR");
    }

    match outcome {
        ToolOutcome::ToolError { stderr_tail, .. } => {
            // Positive case: a *_BASE_URL var is exactly what a catalog
            // entry's base_url_envs would inject, so it must reach the
            // container.
            assert!(stderr_tail.contains("HTTP_GET_BASE_URL=http://example.invalid"));
            // Negative case, in the same test as the positive one so a
            // detector that always reports "not found" can't pass by
            // never actually checking: an unrelated host var must NOT
            // reach the container's environment.
            assert!(!stderr_tail.contains("KUBECLAW_CONFORMANCE_TEST_UNRELATED_VAR"));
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
        timeout: Duration::from_secs(30),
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
        // The property under test is timeout ≪ sleep (this fires well
        // before the fixture's 30s sleep completes), not "timeout is small
        // in absolute terms." At 2s, docker spawn under post-compile/host
        // load could blow the budget before the container even starts,
        // making the start-marker assertion below fail for a reason
        // unrelated to what this test is checking. 10s keeps a 3x margin
        // under the 30s sleep — still unambiguously proving the kill path
        // fires — while giving docker room to actually start under load.
        timeout: Duration::from_secs(10),
    };

    let outcome = run_tool(&req).await.expect("run_tool failed");
    match outcome {
        // The fixture writes this line to stderr *before* it sleeps — its
        // presence proves the container actually started and ran (not just
        // that the harness's own clock elapsed), turning a wedged run into
        // a readable signal instead of a guess.
        ToolOutcome::Timeout { stderr_tail } => {
            assert!(stderr_tail.contains("sleeping past the harness timeout"));
        }
        other => panic!("expected Timeout, got {other:?}"),
    }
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
        timeout: Duration::from_secs(30),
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
        timeout: Duration::from_secs(30),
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

/// `reference/tool-http-request` is the vehicle for `user_services` tools (secret-backends spec §5.1): the coordinator hands it
/// `KUBECLAW_SERVICE_URL`, never a secret. The harness forwards `*_SERVICE_URL` like `*_BASE_URL` and nothing else.
#[tokio::test]
#[serial]
async fn http_request_reference_tool_is_conformant_against_a_service_url() {
    if !docker_available() {
        eprintln!("skipping: docker daemon not reachable");
        return;
    }
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_string("created"))
        .mount(&mock)
        .await;
    // SAFETY: guarded by #[serial].
    unsafe { std::env::set_var("KUBECLAW_SERVICE_URL", format!("{}/s/abc", mock.uri())) };

    build_image(
        "../../reference/tool-http-request",
        "kubeclaw/tool-http-request:conformance-test",
    );

    let req = ToolRunRequest {
        image: "kubeclaw/tool-http-request:conformance-test".to_string(),
        invocation: json!({
            "tool": "http_request",
            "arguments": {"service": "acme", "method": "POST", "path": "/v1/items", "body": {"n": 1}},
            "turn_id": "conformance-test-turn",
            "workspace": "/workspace"
        }),
        token: Some("test-token-value".to_string()),
        timeout: Duration::from_secs(15),
    };
    let outcome = run_tool(&req).await.expect("run_tool failed");
    unsafe { std::env::remove_var("KUBECLAW_SERVICE_URL") };

    match outcome {
        ToolOutcome::Conformant(v) => {
            assert_eq!(v["isError"], false);
            assert_eq!(v["content"][0]["text"], "created");
        }
        other => panic!("expected Conformant, got {other:?}"),
    }
    let seen = mock.received_requests().await.unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].url.path(), "/s/abc/v1/items");
    assert_eq!(
        seen[0]
            .headers
            .get("x-kubeclaw-token")
            .map(|v| v.to_str().unwrap()),
        Some("test-token-value")
    );
}
