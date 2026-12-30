//! Types and helpers shared by the provider implementations: the typed request failure `LlmOutcome::from_error` classifies, the
//! retry policy and its one `send_with_retry` loop, the HTTP client builder, and the SSE buffer cap.

use std::time::Duration;

/// The coordinator's own workload token is short-lived and re-minted on
/// every call rather than cached: caching would mean tracking expiry and
/// refreshing near the boundary, for a mint operation that's a local
/// signature (microseconds), not a network round trip. There's nothing to
/// amortize.
pub(crate) const TOKEN_TTL: Duration = Duration::from_secs(300);

/// Ceiling on a single `POST /v1/messages` round trip, streaming included.
///
/// `reqwest` applies NO request timeout by default, and nothing above this
/// call imposes one either, so without this a provider that accepts the
/// connection and then stalls hangs `run_turn` forever. That is not merely
/// one slow turn: `fire_due_schedules` awaits each `fire_one` serially, so
/// a single wedged originated turn stops EVERY schedule in the deployment
/// from firing again for the life of the process, silently -- the poll loop
/// logs nothing because it never comes back round. Observed directly during
/// M2a Task 10, as four minutes of total scheduler silence on a starved
/// cluster.
///
/// Generous on purpose: a long reply from a real model legitimately streams
/// for minutes, so this is a deadlock breaker, not a latency budget. It must
/// stay comfortably above the tool-Job ceiling in `jobs/k8s/` for the same
/// reason -- expiring first would turn a slow-but-healthy tool result into a
/// failed turn.
pub(crate) const REQUEST_TIMEOUT: Duration = Duration::from_secs(300);

/// How a failed LLM request failed, as the request metrics classify it (`LlmOutcome::from_error`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestFailure {
    /// The broker answered with this non-success HTTP status.
    Status(u16),
    /// The HTTP client's own timeout fired.
    Timeout,
    /// Any other failure to reach the broker or read its stream.
    Transport,
}

/// A failed LLM request: `Display` is the complete message and nothing is chained below it (so `{}`, `{:#}` and `{:?}` print the
/// text once), while the typed [`RequestFailure`] lets the request metrics classify it without parsing text.
#[derive(Debug)]
pub struct LlmRequestError {
    text: String,
    pub failure: RequestFailure,
}

impl LlmRequestError {
    /// Builds the typed error already wrapped in an `anyhow::Error`, which is what every caller returns.
    #[allow(clippy::new_ret_no_self)]
    pub(crate) fn new(text: String, failure: RequestFailure) -> anyhow::Error {
        anyhow::Error::new(LlmRequestError { text, failure })
    }

    /// A failed send or read: `text` is the full message; the failure is `Timeout` when `e` is a client timeout.
    pub(crate) fn from_reqwest(e: &reqwest::Error, text: String) -> anyhow::Error {
        let failure = if e.is_timeout() {
            RequestFailure::Timeout
        } else {
            RequestFailure::Transport
        };
        Self::new(text, failure)
    }
}

#[cfg(test)]
impl LlmRequestError {
    /// A value for tests in other modules (the constructors need a live `reqwest` error or response).
    pub(crate) fn for_test(text: &str, failure: RequestFailure) -> Self {
        LlmRequestError {
            text: text.to_string(),
            failure,
        }
    }
}

impl std::fmt::Display for LlmRequestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

impl std::error::Error for LlmRequestError {}

/// Default for `KUBECLAW_LLM_HEAD_TIMEOUT_SECS`: how long a call of a model that has a fallback chain may wait for the HTTP status and
/// headers (retries included) before it is a `Timeout` and the router hops. Never applied to a model without a chain.
pub const DEFAULT_HEAD_TIMEOUT_SECS: u64 = 60;
/// Default for `KUBECLAW_MODEL_FALLBACK_COOLDOWN_SECS`: how long a model that failed eligibly is skipped by later calls whose chain has
/// another target (0 turns the cooldown off).
pub const DEFAULT_FALLBACK_COOLDOWN_SECS: u64 = 30;

/// The failure class of an error the provider reports INSIDE a 200 stream (a Chat Completions chunk with a top-level `error`, an
/// Anthropic `event: error`): `code` is a numeric status when the server sent one, `kind` its type or code text. Overload, server and
/// rate-limit errors are the eligible classes (`Status(529)`, `Status(500)`, `Status(429)`); every other error has no class.
fn stream_error_failure(kind: &str, code: Option<u64>) -> Option<RequestFailure> {
    if let Some(c) = code.filter(|c| *c == 429 || (500..=599).contains(c)) {
        return Some(RequestFailure::Status(c as u16));
    }
    let k = kind.to_ascii_lowercase();
    if k.contains("timeout") || k.contains("timed_out") {
        Some(RequestFailure::Timeout)
    } else if k.contains("overloaded") {
        Some(RequestFailure::Status(529))
    } else if k.contains("rate_limit") {
        Some(RequestFailure::Status(429))
    } else if ["api_error", "server_error", "internal", "unavailable"]
        .iter()
        .any(|s| k.contains(s))
    {
        Some(RequestFailure::Status(500))
    } else {
        None
    }
}

/// The error for a provider error carried in a stream: a typed [`LlmRequestError`] of the class [`stream_error_failure`] names (so the
/// router may hop when it is the first item and the metrics count it), else a plain error that is final.
pub(crate) fn in_stream_error(
    dialect: &str,
    kind: &str,
    code: Option<u64>,
    message: &str,
) -> anyhow::Error {
    let text = format!(
        "{dialect} stream error ({kind}): {}",
        message.chars().take(300).collect::<String>()
    );
    match stream_error_failure(kind, code) {
        Some(failure) => LlmRequestError::new(text, failure),
        None => anyhow::anyhow!(text),
    }
}

/// Bounded retry for the request/response-status phase only (architecture
/// spec §7.2's failure-mode table: "LLM 429 / overload -> bounded retry
/// with backoff, then a turn error to the channel"). This never touches an
/// already-returned stream -- retrying mid-stream would re-send the whole
/// request and duplicate whatever text/tool-calls the turn loop already
/// saw, which is worse than just failing the turn.
///
/// 3 retries (4 attempts total): small on purpose. `RETRY_BASE_DELAY`
/// doubles each attempt (250ms, 500ms, 1s), so exhausting every retry
/// against a provider that never recovers costs under 2s of real backoff
/// before this bails out to `run_turn`'s existing "turn error to the
/// channel" path -- there's no separate sleep-injection seam because the
/// constants are already small enough for a unit test to eat directly.
pub(crate) const MAX_RETRIES: u32 = 3;
pub(crate) const RETRY_BASE_DELAY: Duration = Duration::from_millis(250);
/// Caps both the exponential backoff above AND a provider-supplied
/// `retry-after` header -- a broker or upstream asking for an hour-long
/// wait is not a request this coordinator process can honour without
/// wedging every other schedule behind it the same way `REQUEST_TIMEOUT`'s
/// doc comment describes.
pub(crate) const MAX_RETRY_DELAY: Duration = Duration::from_secs(10);

/// Reads `retry-after` as a whole number of seconds (the only form
/// Anthropic's own API sends); a missing or non-numeric header (including
/// the rarely-used HTTP-date form) falls back to `None`, letting the
/// caller use its own exponential backoff instead.
pub(crate) fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map(Duration::from_secs)
}

/// The delay before the (attempt+1)-th request, given the previous
/// response's `retry-after` if it sent one. `attempt` is 0 for the delay
/// before the first retry (i.e. after the initial attempt failed).
pub(crate) fn retry_delay(attempt: u32, retry_after: Option<Duration>) -> Duration {
    let backoff = retry_after.unwrap_or_else(|| RETRY_BASE_DELAY * 2u32.pow(attempt));
    backoff.min(MAX_RETRY_DELAY)
}

/// A tool block whose accumulated `input_json_delta` fragments are not JSON at `content_block_stop`. A distinct type so
/// the decoders can hold it PENDING (the block may have been cut by `max_tokens`, docs/specs/2026-10-29-v2-small-interface-items.md
/// 5.3) without losing the text: `Display` is exactly the message this error has always had.
#[derive(Debug)]
pub(crate) struct ToolArgsNotJson(pub(crate) String);

impl std::fmt::Display for ToolArgsNotJson {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ToolArgsNotJson {}

/// Caps how large the unterminated tail of the SSE buffer is allowed to
/// grow. Anthropic's docs don't state a hard per-event size limit, but a
/// real event (a text delta, a `content_block_start`/`_stop`, even an
/// unusually large `input_json_delta` fragment for a big tool argument)
/// stays in the tens-to-low-hundreds-of-bytes range — at most a few KB.
/// 1 MiB is generous enough that no legitimate single event should ever
/// approach it, while still bounding this long-running process's memory
/// against a truncated or adversarial response that never sends the
/// blank-line terminator at all: without a cap, `buf` grows without bound
/// for as long as the connection stays open.
pub(crate) const MAX_SSE_BUFFER_BYTES: usize = 1024 * 1024;

pub(crate) fn check_buffer_within_cap(buf: &str) -> anyhow::Result<()> {
    if buf.len() > MAX_SSE_BUFFER_BYTES {
        anyhow::bail!(
            "SSE buffer exceeded {MAX_SSE_BUFFER_BYTES} bytes without a terminating blank \
             line; aborting to bound memory"
        );
    }
    Ok(())
}

/// The one HTTP client every provider uses: bounded by `REQUEST_TIMEOUT`, never following a redirect (the broker is the only
/// upstream; the gateway passes responses through as-is).
pub(crate) fn http_client() -> reqwest::Client {
    http_client_with(REQUEST_TIMEOUT)
}

/// [`http_client`] with a caller-chosen total timeout (the audio client uses shorter ones); still never follows a redirect.
pub(crate) fn http_client_with(timeout: Duration) -> reqwest::Client {
    reqwest::Client::builder()
        .tls_built_in_native_certs(false)
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("reqwest client with only a timeout set cannot fail to build")
}

/// The text a provider substitutes for an image it cannot send.
pub(crate) const STRAY_IMAGE_TEXT: &str = "[image omitted]";
/// The text a provider substitutes for a document it cannot send.
pub(crate) const OMITTED_DOCUMENT_TEXT: &str = "[document omitted]";

/// POSTs `body` to `url` with the headers `headers()` builds, retrying only the request/response-status phase: a status for which
/// `retryable` holds is retried up to `MAX_RETRIES` times with `retry_delay`. The headers are rebuilt on every attempt (a capability
/// token is re-minted, never cached across the loop: a mint is a local signature, so there is nothing to amortize). A returned `Ok`
/// is a success response whose stream the caller decodes; nothing is retried after that.
pub(crate) async fn send_with_retry(
    http: &reqwest::Client,
    url: &str,
    body: &serde_json::Value,
    retryable: fn(reqwest::StatusCode) -> bool,
    provider: &str,
    headers: impl Fn() -> anyhow::Result<Vec<(&'static str, String)>>,
) -> anyhow::Result<reqwest::Response> {
    send_with_retry_with(
        "LLM",
        url,
        retryable,
        || {
            let mut request = http.post(url);
            for (name, value) in headers()? {
                request = request.header(name, value);
            }
            Ok(request.json(body))
        },
        // A retried attempt is its own request for the metrics; the final attempt is counted by the caller of `complete`.
        |status, secs| {
            crate::turn::metrics::record_llm_request(
                crate::turn::metrics::LlmOutcome::from_status(status.as_u16()),
                provider,
                secs,
            )
        },
    )
    .await
}

/// The retry loop behind [`send_with_retry`], free of the request shape: `build` makes a fresh request for every attempt (so a
/// token or a body is rebuilt, never reused), `what` names the call in the final error (`broker rejected {what} request`) and in the
/// retry log, and `on_retry` is told the status and the seconds of each attempt that is about to be retried.
pub(crate) async fn send_with_retry_with(
    what: &str,
    url: &str,
    retryable: fn(reqwest::StatusCode) -> bool,
    build: impl Fn() -> anyhow::Result<reqwest::RequestBuilder>,
    on_retry: impl Fn(reqwest::StatusCode, f64),
) -> anyhow::Result<reqwest::Response> {
    let mut attempt = 0u32;
    loop {
        let request = build()?;
        let attempt_started = std::time::Instant::now();
        let resp = request.send().await.map_err(|e| {
            LlmRequestError::from_reqwest(&e, format!("calling broker at {url}: {e}"))
        })?;

        let status = resp.status();
        if status.is_success() {
            return Ok(resp);
        }
        if attempt >= MAX_RETRIES || !retryable(status) {
            // `error_for_status` only errors for 4xx and 5xx; a status that is neither (a redirect, since none is followed) gets its own text
            // rather than a panic.
            let err = match resp.error_for_status() {
                Err(e) => e.to_string(),
                Ok(r) => format!("unexpected HTTP status {}", r.status()),
            };
            return Err(LlmRequestError::new(
                format!("broker rejected {what} request: {err}"),
                RequestFailure::Status(status.as_u16()),
            ));
        }
        on_retry(status, attempt_started.elapsed().as_secs_f64());
        let delay = retry_delay(attempt, parse_retry_after(resp.headers()));
        tracing::warn!(
            %status,
            attempt = attempt + 1,
            max_retries = MAX_RETRIES,
            delay_ms = delay.as_millis() as u64,
            "{what} request failed with a retryable status; retrying"
        );
        tokio::time::sleep(delay).await;
        attempt += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn in_stream_errors_are_typed_by_class() {
        use RequestFailure::Status;
        let class = |kind: &str, code: Option<u64>| {
            in_stream_error("x", kind, code, "m")
                .downcast_ref::<LlmRequestError>()
                .map(|e| e.failure)
        };
        assert_eq!(class("overloaded_error", None), Some(Status(529)));
        assert_eq!(class("api_error", None), Some(Status(500)));
        assert_eq!(class("server_error", None), Some(Status(500)));
        assert_eq!(class("", Some(503)), Some(Status(503)));
        assert_eq!(class("", Some(429)), Some(Status(429)));
        assert_eq!(class("rate_limit_exceeded", None), Some(Status(429)));
        assert_eq!(class("timeout_error", None), Some(RequestFailure::Timeout));
        assert_eq!(class("timeout", None), Some(RequestFailure::Timeout));
        assert_eq!(class("invalid_request_error", None), None);
        assert_eq!(class("", Some(400)), None);
    }

    #[test]
    fn retry_delay_doubles_with_no_retry_after_header() {
        assert_eq!(retry_delay(0, None), RETRY_BASE_DELAY);
        assert_eq!(retry_delay(1, None), RETRY_BASE_DELAY * 2);
        assert_eq!(retry_delay(2, None), RETRY_BASE_DELAY * 4);
    }

    #[test]
    fn retry_delay_honours_a_provided_retry_after_over_the_exponential_default() {
        let honoured = Duration::from_secs(1);
        assert_eq!(retry_delay(0, Some(honoured)), honoured);
        // Positive control: the same attempt with no header falls back to
        // the exponential default, proving the difference above really came
        // from the header, not from some other branch.
        assert_eq!(retry_delay(0, None), RETRY_BASE_DELAY);
    }

    #[test]
    fn retry_delay_caps_an_oversized_retry_after_header() {
        assert_eq!(
            retry_delay(0, Some(Duration::from_secs(3600))),
            MAX_RETRY_DELAY
        );
    }

    #[test]
    fn parse_retry_after_reads_whole_seconds_and_ignores_anything_else() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(reqwest::header::RETRY_AFTER, "5".parse().unwrap());
        assert_eq!(parse_retry_after(&headers), Some(Duration::from_secs(5)));

        // Missing header entirely.
        assert_eq!(parse_retry_after(&reqwest::header::HeaderMap::new()), None);

        // The HTTP-date form real servers may send is deliberately not
        // supported (see this function's doc comment) -- must fall back to
        // `None`, not panic or misparse.
        let mut date_headers = reqwest::header::HeaderMap::new();
        date_headers.insert(
            reqwest::header::RETRY_AFTER,
            "Wed, 21 Oct 2026 07:28:00 GMT".parse().unwrap(),
        );
        assert_eq!(parse_retry_after(&date_headers), None);
    }

    fn only_503(s: reqwest::StatusCode) -> bool {
        s.as_u16() == 503
    }

    async fn post(
        server: &MockServer,
        retryable: fn(reqwest::StatusCode) -> bool,
        calls: &AtomicUsize,
    ) -> anyhow::Result<reqwest::Response> {
        send_with_retry(
            &http_client(),
            &format!("{}/x", server.uri()),
            &serde_json::json!({"a": 1}),
            retryable,
            "test",
            || {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(vec![("x-test", "v".to_string())])
            },
        )
        .await
    }

    #[tokio::test]
    async fn a_429_then_200_recovers_and_the_headers_are_rebuilt() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/x"))
            .respond_with(ResponseTemplate::new(429))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/x"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        let calls = AtomicUsize::new(0);
        let resp = post(&server, |s| s.as_u16() == 429, &calls).await.unwrap();
        assert!(resp.status().is_success());
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "the header closure runs once per attempt"
        );
        let reqs = server.received_requests().await.unwrap();
        assert!(reqs.iter().all(|r| r.headers.get("x-test").is_some()));
    }

    #[tokio::test]
    async fn a_retried_attempt_is_counted_under_its_provider() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/x"))
            .respond_with(ResponseTemplate::new(429))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/x"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        let count = |outcome: &str| {
            let mut out = String::new();
            crate::turn::metrics::render(&mut out);
            let key = format!(
                "kubeclaw_llm_requests_total{{outcome=\"{outcome}\",provider=\"common-retry-test\"}} "
            );
            out.lines()
                .find_map(|l| l.strip_prefix(key.as_str()))
                .map_or(0, |v| v.parse::<u64>().unwrap())
        };
        let resp = send_with_retry(
            &http_client(),
            &format!("{}/x", server.uri()),
            &serde_json::json!({"a": 1}),
            |s| s.as_u16() == 429,
            "common-retry-test",
            || Ok(vec![]),
        )
        .await
        .unwrap();
        assert!(resp.status().is_success());
        assert_eq!(count("http_429"), 1);
        assert_eq!(count("ok"), 0, "the final attempt is counted by the caller");
    }

    #[tokio::test]
    async fn a_400_is_not_retried_and_is_status_400() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/x"))
            .respond_with(ResponseTemplate::new(400))
            .mount(&server)
            .await;
        let calls = AtomicUsize::new(0);
        let err = post(&server, |s| s.as_u16() == 429, &calls)
            .await
            .unwrap_err();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let e = err.downcast_ref::<LlmRequestError>().expect("typed error");
        assert_eq!(e.failure, RequestFailure::Status(400));
        assert!(e.to_string().starts_with("broker rejected LLM request:"));
    }

    #[tokio::test]
    async fn the_retryable_predicate_is_honoured() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/x"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        let calls = AtomicUsize::new(0);
        let err = post(&server, only_503, &calls).await.unwrap_err();
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "a 500 is final when the predicate says so"
        );
        assert_eq!(
            err.downcast_ref::<LlmRequestError>().unwrap().failure,
            RequestFailure::Status(500)
        );
    }

    #[tokio::test]
    async fn a_retryable_status_that_never_recovers_exhausts_after_four_attempts() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/x"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&server)
            .await;
        let calls = AtomicUsize::new(0);
        let err = post(&server, only_503, &calls).await.unwrap_err();
        assert_eq!(calls.load(Ordering::SeqCst), (MAX_RETRIES + 1) as usize);
        assert_eq!(
            err.downcast_ref::<LlmRequestError>().unwrap().failure,
            RequestFailure::Status(503)
        );
    }

    #[tokio::test]
    async fn send_with_retry_with_builds_every_attempt_and_reports_retries() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/x"))
            .respond_with(ResponseTemplate::new(503))
            .up_to_n_times(2)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/x"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        let http = http_client();
        let url = format!("{}/x", server.uri());
        let built = AtomicUsize::new(0);
        let retried = std::sync::Mutex::new(Vec::new());
        let resp = send_with_retry_with(
            "audio",
            &url,
            only_503,
            || {
                built.fetch_add(1, Ordering::SeqCst);
                Ok(http.post(&url).body("raw"))
            },
            |status, secs| {
                assert!(secs >= 0.0);
                retried.lock().unwrap().push(status.as_u16());
            },
        )
        .await
        .unwrap();
        assert!(resp.status().is_success());
        assert_eq!(built.load(Ordering::SeqCst), 3);
        assert_eq!(*retried.lock().unwrap(), vec![503, 503]);
        assert_eq!(server.received_requests().await.unwrap().len(), 3);
    }

    #[tokio::test]
    async fn send_with_retry_with_names_what_in_the_final_error() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/x"))
            .respond_with(ResponseTemplate::new(400))
            .mount(&server)
            .await;
        let http = http_client();
        let url = format!("{}/x", server.uri());
        let err = send_with_retry_with("audio", &url, only_503, || Ok(http.post(&url)), |_, _| {})
            .await
            .unwrap_err();
        let e = err.downcast_ref::<LlmRequestError>().expect("typed error");
        assert_eq!(e.failure, RequestFailure::Status(400));
        assert!(e.to_string().starts_with("broker rejected audio request:"));
    }
}
