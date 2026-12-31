//! The workload gateway's generic upstream client
//! (docs/specs/2026-10-05-v2-gateway-embeddings.md §3.4, §4). Generalises the old
//! `AnthropicProvider::forward`: the caller's body is POSTed VERBATIM to the broker's
//! `<entry id><path>` route with a freshly minted COORDINATOR token naming that entry
//! id (a catalog entry id is also its credential id -- there is no separate
//! credential-id concept, see the catalog schema). The upstream request carries ONLY
//! that token, `content-type` and the operation's extra headers, and the client
//! accepts an extra header ONLY if its name is in `ALLOWED_EXTRA_HEADERS` (a fixed
//! allowlist; a new operation extends it deliberately) and refuses everything else before
//! any I/O, so the allowlist is enforced here and not only by each operation's discipline. One
//! attempt, no retry, redirects never followed, 300 s ceiling.
use super::common::{REQUEST_TIMEOUT, TOKEN_TTL};
use axum::http::{HeaderName, HeaderValue};
use kubeclaw_broker::{CredentialId, KeyRing};

/// The ONLY extra upstream headers an operation may supply. Anything else (credentials,
/// hop-by-hop, framing, vendor keys, proxy headers) is refused. Extend deliberately.
const ALLOWED_EXTRA_HEADERS: &[&str] = &["anthropic-version"];

/// Why `UpstreamClient::forward` failed. `Refused` is a gateway programming/config error
/// (a disallowed header, a token that cannot be minted); `Transport` is the network/broker.
#[derive(Debug)]
pub enum UpstreamError {
    Refused(anyhow::Error),
    Transport(anyhow::Error),
}

/// Where one gateway operation's upstream lives: a broker catalog entry id (also the
/// credential id minted into the coordinator's token) and the path beneath it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpstreamRoute {
    pub entry_id: String,
    pub path: String,
}

impl UpstreamRoute {
    pub fn new(entry_id: &str, path: &str) -> Self {
        UpstreamRoute {
            entry_id: entry_id.to_string(),
            path: path.to_string(),
        }
    }
}

pub struct UpstreamClient {
    broker_base_url: String,
    http: reqwest::Client,
    keyring: KeyRing,
}

impl UpstreamClient {
    pub fn new(broker_base_url: String, keyring: KeyRing) -> Self {
        UpstreamClient {
            broker_base_url,
            http: reqwest::Client::builder()
                .tls_built_in_native_certs(false)
                .timeout(REQUEST_TIMEOUT)
                // The broker is the only upstream; a redirect is never followed
                // (the gateway passes responses through as-is).
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .expect("reqwest client with only a timeout set cannot fail to build"),
            keyring,
        }
    }

    pub async fn forward(
        &self,
        route: &UpstreamRoute,
        body: bytes::Bytes,
        extra_headers: &[(HeaderName, HeaderValue)],
    ) -> Result<reqwest::Response, UpstreamError> {
        for (name, _) in extra_headers {
            if !ALLOWED_EXTRA_HEADERS.contains(&name.as_str()) {
                return Err(UpstreamError::Refused(anyhow::anyhow!(
                    "an operation tried to forward the non-allowlisted header {name} upstream"
                )));
            }
        }
        let url = format!("{}/{}{}", self.broker_base_url, route.entry_id, route.path);
        let token = self
            .keyring
            .mint(
                "coordinator",
                "coordinator",
                &[CredentialId(route.entry_id.clone())],
                TOKEN_TTL,
                // unscoped: model provider call
                &kubeclaw_broker::ScopeClaim::Unscoped,
            )
            .map_err(UpstreamError::Refused)?;
        let mut req = self
            .http
            .post(&url)
            .header(kubeclaw_proto::TOKEN_HEADER, token)
            .header("content-type", "application/json");
        for (name, value) in extra_headers {
            req = req.header(name.clone(), value.clone());
        }
        req.body(body)
            .send()
            .await
            .map_err(|e| UpstreamError::Transport(anyhow::anyhow!("calling broker at {url}: {e}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::{matchers, Mock, MockServer, ResponseTemplate};

    fn route(entry: &str, path: &str) -> UpstreamRoute {
        UpstreamRoute {
            entry_id: entry.into(),
            path: path.into(),
        }
    }
    fn ring_and_client(server: &MockServer) -> (KeyRing, UpstreamClient) {
        let ring = KeyRing::generate("k1");
        let client = UpstreamClient::new(server.uri(), ring.clone());
        (ring, client)
    }
    fn hv(v: &str) -> HeaderValue {
        HeaderValue::from_str(v).unwrap()
    }

    #[tokio::test]
    async fn the_url_is_entry_plus_path_and_the_token_names_exactly_that_entry() {
        let server = MockServer::start().await;
        Mock::given(matchers::method("POST"))
            .and(matchers::path("/embeddings/v1/embeddings"))
            .respond_with(ResponseTemplate::new(200).set_body_string("ok"))
            .mount(&server)
            .await;
        let (ring, client) = ring_and_client(&server);
        let resp = client
            .forward(
                &route("embeddings", "/v1/embeddings"),
                bytes::Bytes::from_static(b"{\"a\": 1}"),
                &[],
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let reqs = server.received_requests().await.unwrap();
        assert_eq!(reqs.len(), 1);
        assert_eq!(
            reqs[0].body, b"{\"a\": 1}",
            "the body is forwarded verbatim"
        );
        let tok = reqs[0]
            .headers
            .get(kubeclaw_proto::TOKEN_HEADER)
            .expect("the coordinator token")
            .to_str()
            .unwrap();
        let claims = ring.verify(tok).expect("a real broker token");
        assert_eq!(claims.workload, "coordinator");
        assert_eq!(claims.creds, vec!["embeddings".to_string()]);
        assert_eq!(
            reqs[0].headers.get("content-type").unwrap(),
            "application/json"
        );
    }

    #[tokio::test]
    async fn only_the_token_content_type_and_the_supplied_extras_are_sent() {
        let server = MockServer::start().await;
        Mock::given(matchers::any())
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        let (_ring, client) = ring_and_client(&server);
        client
            .forward(
                &route("anthropic", "/v1/messages"),
                bytes::Bytes::from_static(b"{}"),
                &[(
                    HeaderName::from_static("anthropic-version"),
                    hv("2023-06-01"),
                )],
            )
            .await
            .unwrap();
        let reqs = server.received_requests().await.unwrap();
        let names: Vec<String> = reqs[0]
            .headers
            .keys()
            .map(|k| k.as_str().to_string())
            .collect();
        for n in &names {
            assert!(
                [
                    "x-kubeclaw-token",
                    "content-type",
                    "anthropic-version",
                    "host",
                    "content-length",
                    "accept",
                    "accept-encoding"
                ]
                .contains(&n.as_str()),
                "unexpected upstream header {n}: {names:?}"
            );
        }
        // positive control: the extra and the token were really sent
        assert!(names.contains(&"anthropic-version".to_string()));
        assert!(names.contains(&"x-kubeclaw-token".to_string()));
    }

    #[tokio::test]
    async fn an_operation_supplied_credential_or_framing_header_is_refused_and_nothing_is_sent() {
        let server = MockServer::start().await;
        Mock::given(matchers::any())
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        let (_ring, client) = ring_and_client(&server);
        for name in [
            "authorization",
            "Authorization",
            "x-api-key",
            "x-kubeclaw-delegation",
            "x-kubeclaw-token",
            "cookie",
            "host",
            "content-length",
            "content-type",
            "proxy-authorization",
            "connection",
            "transfer-encoding",
            "x-goog-api-key",
            "anthropic-beta",
        ] {
            let r = client
                .forward(
                    &route("anthropic", "/v1/messages"),
                    bytes::Bytes::from_static(b"{}"),
                    &[(HeaderName::from_bytes(name.as_bytes()).unwrap(), hv("v"))],
                )
                .await;
            assert!(
                matches!(r, Err(UpstreamError::Refused(_))),
                "{name} must be refused (as Refused, not Transport)"
            );
        }
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            0,
            "a refused extra header means the request is never sent"
        );
        // positive control: an allowed extra goes through
        client
            .forward(
                &route("anthropic", "/v1/messages"),
                bytes::Bytes::from_static(b"{}"),
                &[(
                    HeaderName::from_static("anthropic-version"),
                    hv("2023-06-01"),
                )],
            )
            .await
            .unwrap();
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_redirect_is_returned_not_followed_and_a_dead_broker_is_an_error() {
        let server = MockServer::start().await;
        Mock::given(matchers::path("/embeddings/v1/embeddings"))
            .respond_with(
                ResponseTemplate::new(302).insert_header("location", "http://127.0.0.1:1/evil"),
            )
            .mount(&server)
            .await;
        let (ring, client) = ring_and_client(&server);
        let resp = client
            .forward(
                &route("embeddings", "/v1/embeddings"),
                bytes::Bytes::from_static(b"{}"),
                &[],
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), 302, "the redirect is the answer");
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
        let dead = UpstreamClient::new("http://127.0.0.1:1".into(), ring);
        assert!(matches!(
            dead.forward(
                &route("embeddings", "/v1/embeddings"),
                bytes::Bytes::from_static(b"{}"),
                &[]
            )
            .await,
            Err(UpstreamError::Transport(_))
        ));
    }
}
