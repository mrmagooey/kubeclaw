use super::*;
use serde_json::json;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn client() -> reqwest::Client {
    build_client().expect("the real client builder")
}

fn spec(args: serde_json::Value) -> RequestSpec {
    parse_arguments(&args).expect("valid arguments")
}

fn refusal(args: serde_json::Value) -> String {
    parse_arguments(&args).expect_err("these arguments must be refused")
}

#[tokio::test]
async fn token_travels_in_the_broker_header_and_never_in_authorization() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/s/abc/status"))
        .respond_with(ResponseTemplate::new(200).set_body_string("ok"))
        .mount(&server)
        .await;
    let base = format!("{}/s/abc", server.uri());

    let result = do_request(
        &base,
        &spec(json!({"path": "/status"})),
        "the-token",
        &client(),
    )
    .await;

    assert_eq!(
        result,
        CallToolResult {
            content: vec![ContentBlock {
                kind: "text".into(),
                text: "ok".into()
            }],
            is_error: false,
        }
    );
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1, "exactly one request to the service URL");
    assert_eq!(
        requests[0]
            .headers
            .get("x-kubeclaw-token")
            .map(|v| v.to_str().unwrap()),
        Some("the-token")
    );
    assert!(
        requests[0].headers.get("authorization").is_none(),
        "the broker strips Authorization before it looks for a token; sending the token there always 401s"
    );
}

#[test]
fn defaults_are_a_get_of_the_root() {
    let s = spec(json!({"service": "acme"}));
    assert_eq!(s.method, Method::GET);
    assert_eq!(s.path, "/");
    assert!(s.headers.is_empty());
    assert!(s.body.is_none());
}

#[tokio::test]
async fn method_path_and_query_are_appended_to_the_service_url() {
    let server = MockServer::start().await;
    Mock::given(method("DELETE"))
        .and(path("/s/abc/v1/items/7"))
        .and(query_param("force", "1"))
        .respond_with(ResponseTemplate::new(200).set_body_string("gone"))
        .mount(&server)
        .await;
    let base = format!("{}/s/abc", server.uri());

    let result = do_request(
        &base,
        &spec(json!({"service": "acme", "method": "delete", "path": "/v1/items/7?force=1"})),
        "t",
        &client(),
    )
    .await;

    assert!(!result.is_error, "{result:?}");
    assert_eq!(result.content[0].text, "gone");
}

#[tokio::test]
async fn a_json_body_is_serialised_with_a_json_content_type() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/s/abc/v1/items"))
        .respond_with(ResponseTemplate::new(201).set_body_string("created"))
        .mount(&server)
        .await;
    let base = format!("{}/s/abc", server.uri());

    let result = do_request(
        &base,
        &spec(json!({"method": "POST", "path": "/v1/items", "body": {"n": 1}})),
        "t",
        &client(),
    )
    .await;

    assert!(!result.is_error, "{result:?}");
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests[0].body, br#"{"n":1}"#.to_vec());
    assert_eq!(
        requests[0]
            .headers
            .get("content-type")
            .map(|v| v.to_str().unwrap()),
        Some("application/json")
    );
}

#[tokio::test]
async fn a_string_body_is_sent_verbatim_as_text() {
    let server = MockServer::start().await;
    Mock::given(method("PUT"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    let base = format!("{}/s/abc", server.uri());

    do_request(
        &base,
        &spec(json!({"method": "PUT", "path": "/x", "body": "line1\nline2"})),
        "t",
        &client(),
    )
    .await;

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests[0].body, b"line1\nline2".to_vec());
    assert_eq!(
        requests[0]
            .headers
            .get("content-type")
            .map(|v| v.to_str().unwrap()),
        Some("text/plain; charset=utf-8")
    );
}

/// The vehicle's whole point for Task 12: it does NOT filter caller headers. The broker is what strips `Authorization`,
/// `Host` and the descriptor's position header; a tool that pre-filtered them would hide a broker regression.
#[tokio::test]
async fn caller_headers_are_forwarded_so_the_broker_has_to_strip_them() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    let base = format!("{}/s/abc", server.uri());

    do_request(
        &base,
        &spec(json!({"path": "/headers", "headers": {"Authorization": "Bearer attacker", "X-Api-Key": "attacker"}})),
        "cap-token",
        &client(),
    )
    .await;

    let requests = server.received_requests().await.unwrap();
    assert_eq!(
        requests[0]
            .headers
            .get("authorization")
            .map(|v| v.to_str().unwrap()),
        Some("Bearer attacker")
    );
    assert_eq!(
        requests[0]
            .headers
            .get("x-api-key")
            .map(|v| v.to_str().unwrap()),
        Some("attacker")
    );
    assert_eq!(
        requests[0]
            .headers
            .get("x-kubeclaw-token")
            .map(|v| v.to_str().unwrap()),
        Some("cap-token"),
        "the capability header is the tool's, whatever the caller sends"
    );
}

#[test]
fn the_capability_header_cannot_be_set_or_overridden_by_the_caller() {
    for name in ["x-kubeclaw-token", "X-KubeClaw-Token"] {
        let msg = refusal(json!({"headers": {name: "stolen"}}));
        assert!(msg.contains("capability"), "{name}: {msg}");
    }
}

#[test]
fn malformed_arguments_are_refused_with_a_readable_reason() {
    let cases = [
        (json!({"method": "TRACE"}), "unsupported method"),
        (
            json!({"path": "no-leading-slash"}),
            "path must start with '/'",
        ),
        (json!({"path": "/has space"}), "path"),
        (json!({"path": "/frag#ment"}), "path"),
        (json!({"path": "/back\\slash"}), "path"),
        (json!({"unknown_field": 1}), "invalid arguments"),
        (
            json!({"method": "GET", "body": "x"}),
            "GET cannot carry a body",
        ),
        (json!({"headers": {"bad name": "v"}}), "header name"),
        (json!({"headers": {"X-Ok": "line\nbreak"}}), "header value"),
        (
            json!({"path": format!("/{}", "a".repeat(MAX_PATH_BYTES))}),
            "path",
        ),
        (
            json!({"method": "POST", "body": "b".repeat(MAX_REQUEST_BODY_BYTES + 1)}),
            "body",
        ),
    ];
    for (args, needle) in cases {
        let msg = refusal(args.clone());
        assert!(
            msg.contains(needle),
            "{args}: expected {needle:?} in {msg:?}"
        );
    }
    // positive control: the same shapes with valid values parse
    assert!(parse_arguments(
        &json!({"method": "POST", "path": "/ok", "body": "b", "headers": {"X-Ok": "v"}})
    )
    .is_ok());
}

#[tokio::test]
async fn a_redirect_is_reported_and_never_followed() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/s/abc/start"))
        .respond_with(
            ResponseTemplate::new(302).insert_header("Location", "http://127.0.0.1:1/internal"),
        )
        .mount(&server)
        .await;
    let base = format!("{}/s/abc", server.uri());

    let result = do_request(&base, &spec(json!({"path": "/start"})), "t", &client()).await;

    assert!(result.is_error);
    assert!(result.content[0].text.contains("302"), "{result:?}");
    assert_eq!(
        server.received_requests().await.unwrap().len(),
        1,
        "no second hop"
    );
}

#[tokio::test]
async fn an_upstream_error_status_is_reported_as_is_error() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(503).set_body_string("down"))
        .mount(&server)
        .await;
    let base = format!("{}/s/abc", server.uri());

    let result = do_request(&base, &spec(json!({})), "t", &client()).await;

    assert!(result.is_error);
    assert!(result.content[0].text.contains("503") && result.content[0].text.contains("down"));
}

#[tokio::test]
async fn a_long_response_is_truncated_at_the_cap() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(200).set_body_string("a".repeat(MAX_RESPONSE_BYTES + 10)),
        )
        .mount(&server)
        .await;
    let base = format!("{}/s/abc", server.uri());

    let result = do_request(&base, &spec(json!({})), "t", &client()).await;

    assert!(!result.is_error);
    let text = &result.content[0].text;
    assert!(
        text.contains("truncated"),
        "the model must be told the body was cut"
    );
    assert!(text.len() < MAX_RESPONSE_BYTES + 100, "len {}", text.len());
}

#[test]
fn the_service_url_must_be_an_http_url_and_loses_trailing_slashes() {
    assert_eq!(
        service_url(Some("http://broker:8443/s/abc//".into())).unwrap(),
        "http://broker:8443/s/abc"
    );
    assert!(service_url(None)
        .unwrap_err()
        .to_string()
        .contains("KUBECLAW_SERVICE_URL"));
    assert!(service_url(Some(String::new())).is_err());
    assert!(service_url(Some("ftp://x/s/a".into())).is_err());
}

#[test]
fn a_missing_token_file_is_a_readable_error_not_a_panic() {
    let err = read_token("/no/such/path/token").unwrap_err();
    assert!(err.to_string().contains("/no/such/path/token"));
}

/// Pins the exact shape the coordinator's `map_broker_codes` recognises to turn a broker refusal into a `/secret <name>` hint:
/// `upstream returned <status line>: <the whole raw body>`, nothing trimmed or appended.
#[tokio::test]
async fn a_broker_refusal_is_surfaced_in_the_exact_shape_the_coordinator_hint_parser_expects() {
    let server = MockServer::start().await;
    let body = r#"{"error":"secret missing","code":"secret_missing"}"#;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(424).set_body_raw(body, "application/json"))
        .mount(&server)
        .await;
    let base = format!("{}/s/abc", server.uri());

    let result = do_request(&base, &spec(json!({"path": "/x"})), "t", &client()).await;

    assert!(result.is_error);
    assert_eq!(
        result.content,
        vec![ContentBlock {
            kind: "text".into(),
            text: format!("upstream returned 424 Failed Dependency: {body}"),
        }]
    );
}

#[test]
fn a_path_cannot_climb_out_of_the_service_base_or_name_another_origin() {
    for p in [
        "/../x",
        "/a/../../x",
        "/./x",
        "/%2e%2e/x",
        "/a/%2E%2e/b",
        "http://evil/x",
        "@evil/x",
        "?q=1",
    ] {
        assert!(
            parse_arguments(&json!({"path": p})).is_err(),
            "{p} must be refused"
        );
    }
    assert!(
        parse_arguments(&json!({"path": "/a/b.c/..d/e?x=../y"})).is_ok(),
        "dots inside names and the query are fine"
    );
}
