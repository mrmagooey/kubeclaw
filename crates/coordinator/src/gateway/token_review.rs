//! The TokenReview seam of the workload-identity exchange (docs/specs/2026-10-07-v2-workload-identity.md §7.6).
//! `TokenReviewer` is the one place the coordinator asks the Kubernetes apiserver "is this ServiceAccount token
//! authentic, for this audience, and which user/pod is behind it?". `K8sTokenReviewer` wraps the coordinator's existing
//! `kube::Client`; `FakeTokenReviewer` exists only under `cfg(any(test, feature = "test-fakes"))`, so no production build can construct a
//! reviewer that trusts an unverified token.
//!
//! A reviewer returns `Err` when it could not obtain an answer (transport, 401/403/5xx from the apiserver): the handler
//! turns that into `503 token_review_unavailable` and never treats it as a verdict. An `Ok` is always a real answer,
//! including `authenticated: false`.

use async_trait::async_trait;
use k8s_openapi::api::authentication::v1::{TokenReview, TokenReviewSpec, TokenReviewStatus};
use kube::api::PostParams;
use std::collections::BTreeMap;
#[cfg(any(test, feature = "test-fakes"))]
use std::sync::atomic::{AtomicUsize, Ordering};
#[cfg(any(test, feature = "test-fakes"))]
use std::sync::Arc;

/// The audience a workload's projected ServiceAccount token must carry.
pub const REVIEW_AUDIENCE: &str = "kubeclaw";

/// What the apiserver (or a fake) said about a token. Only the fields the exchange needs.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ReviewOutcome {
    pub authenticated: bool,
    /// `status.error`; an empty string is normalised to `None`.
    pub error: Option<String>,
    /// `status.audiences`: the audiences of `spec.audiences` that the token matched.
    pub audiences: Vec<String>,
    /// `status.user.username`, e.g. `system:serviceaccount:<ns>:<sa>`.
    pub username: Option<String>,
    /// `status.user.extra`, which carries `authentication.kubernetes.io/pod-name` for a pod-bound token.
    pub extra: BTreeMap<String, Vec<String>>,
}

impl ReviewOutcome {
    /// A fully valid, pod-bound, `kubeclaw`-audience answer for `username`.
    pub fn pod_bound(username: &str) -> Self {
        Self::pod_bound_with(username, "pod-1")
    }

    pub fn pod_bound_with(username: &str, pod: &str) -> Self {
        ReviewOutcome {
            authenticated: true,
            error: None,
            audiences: vec![REVIEW_AUDIENCE.to_string()],
            username: Some(username.to_string()),
            extra: BTreeMap::from([(
                "authentication.kubernetes.io/pod-name".to_string(),
                vec![pod.to_string()],
            )]),
        }
    }
}

#[async_trait]
pub trait TokenReviewer: Send + Sync {
    async fn review(&self, token: &str) -> anyhow::Result<ReviewOutcome>;
}

pub(crate) fn outcome_from_status(status: Option<TokenReviewStatus>) -> ReviewOutcome {
    let Some(status) = status else {
        return ReviewOutcome::default();
    };
    let user = status.user.unwrap_or_default();
    ReviewOutcome {
        authenticated: status.authenticated.unwrap_or(false),
        error: status.error.filter(|e| !e.is_empty()),
        audiences: status.audiences.unwrap_or_default(),
        username: user.username,
        extra: user.extra.unwrap_or_default(),
    }
}

/// The production reviewer: `POST /apis/authentication.k8s.io/v1/tokenreviews` with `spec.audiences = ["kubeclaw"]`.
/// Needs the coordinator's ServiceAccount bound to `system:auth-delegator` (deploy/base/coordinator-rbac.yaml).
pub struct K8sTokenReviewer {
    client: kube::Client,
}

impl K8sTokenReviewer {
    pub fn new(client: kube::Client) -> Self {
        Self { client }
    }
}

#[async_trait]
impl TokenReviewer for K8sTokenReviewer {
    async fn review(&self, token: &str) -> anyhow::Result<ReviewOutcome> {
        let api: kube::Api<TokenReview> = kube::Api::all(self.client.clone());
        let request = TokenReview {
            metadata: Default::default(),
            spec: TokenReviewSpec {
                token: Some(token.to_string()),
                audiences: Some(vec![REVIEW_AUDIENCE.to_string()]),
            },
            status: None,
        };
        let answer = api.create(&PostParams::default(), &request).await?;
        Ok(outcome_from_status(answer.status))
    }
}

/// `KUBECLAW_JOB_RUNNER=none`: there is no apiserver to ask, so every review is refused (`Err`, which the handler
/// turns into `503 token_review_unavailable`). The workload-identity exchange therefore fails closed.
pub struct DisabledTokenReviewer;

#[async_trait]
impl TokenReviewer for DisabledTokenReviewer {
    async fn review(&self, _token: &str) -> anyhow::Result<ReviewOutcome> {
        anyhow::bail!("token review is disabled: KUBECLAW_JOB_RUNNER=none")
    }
}

#[cfg(any(test, feature = "test-fakes"))]
type Answer = dyn Fn(&str) -> anyhow::Result<ReviewOutcome> + Send + Sync;

/// A scripted reviewer that counts its calls (the integration suites assert "the apiserver was / was not asked").
///
/// WARNING: test-only (`cfg(any(test, feature = "test-fakes"))`). [`FakeTokenReviewer::trusting`] believes the token's
/// own UNVERIFIED `sub`; it must never be reachable from a production build or wiring.
#[cfg(any(test, feature = "test-fakes"))]
pub struct FakeTokenReviewer {
    calls: AtomicUsize,
    answer: Box<Answer>,
}

#[cfg(any(test, feature = "test-fakes"))]
impl FakeTokenReviewer {
    pub fn new(
        answer: impl Fn(&str) -> anyhow::Result<ReviewOutcome> + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            calls: AtomicUsize::new(0),
            answer: Box::new(answer),
        })
    }

    /// Trusts the token's own (unverified) `sub` and returns a pod-bound answer for it, EXCEPT for a token whose header
    /// says `alg: none`, which a real apiserver rejects (so the pre-check passing it is harmless).
    pub fn trusting() -> Arc<Self> {
        Self::new(|token| {
            let (header, payload) = unverified_parts(token);
            if header.get("alg").and_then(|a| a.as_str()) == Some("none") {
                return Ok(ReviewOutcome {
                    error: Some("token is not signed".to_string()),
                    ..Default::default()
                });
            }
            match payload.get("sub").and_then(|s| s.as_str()) {
                Some(sub) => Ok(ReviewOutcome::pod_bound(sub)),
                None => Ok(ReviewOutcome::default()),
            }
        })
    }

    pub fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[cfg(any(test, feature = "test-fakes"))]
fn unverified_parts(token: &str) -> (serde_json::Value, serde_json::Value) {
    use base64::Engine as _;
    let decode = |seg: Option<&str>| {
        seg.and_then(|s| {
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(s)
                .ok()
        })
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .unwrap_or(serde_json::Value::Null)
    };
    let mut parts = token.split('.');
    let header = decode(parts.next());
    let payload = decode(parts.next());
    (header, payload)
}

#[cfg(any(test, feature = "test-fakes"))]
#[async_trait]
impl TokenReviewer for FakeTokenReviewer {
    async fn review(&self, token: &str) -> anyhow::Result<ReviewOutcome> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        (self.answer)(token)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use http_body_util::{BodyExt, Full};
    use k8s_openapi::api::authentication::v1::UserInfo;
    use serde_json::{json, Value};
    use std::sync::Mutex;

    #[tokio::test]
    async fn the_disabled_reviewer_refuses_every_token() {
        let err = DisabledTokenReviewer.review("anything").await.unwrap_err();
        assert!(err.to_string().contains("KUBECLAW_JOB_RUNNER=none"));
    }

    type Seen = Arc<Mutex<Vec<(String, String, Value)>>>;

    /// A `kube::Client` over a fake apiserver that answers every call with `status` and `body` and records
    /// `(method, path, request body)`.
    fn mock(status: u16, body: Value) -> (kube::Client, Seen) {
        let seen: Seen = Arc::default();
        let recorded = seen.clone();
        let svc = tower::service_fn(move |req: http::Request<kube::client::Body>| {
            let (body, recorded) = (body.clone(), recorded.clone());
            async move {
                let (parts, req_body) = req.into_parts();
                let bytes = req_body.collect().await.expect("request body").to_bytes();
                let json: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
                recorded.lock().unwrap().push((
                    parts.method.to_string(),
                    parts.uri.path().to_string(),
                    json,
                ));
                Ok::<_, std::convert::Infallible>(
                    http::Response::builder()
                        .status(status)
                        .header("content-type", "application/json")
                        .body(Full::new(Bytes::from(body.to_string())))
                        .unwrap(),
                )
            }
        });
        (kube::Client::new(svc, "kubeclaw".to_string()), seen)
    }

    fn review_json(status: Value) -> Value {
        json!({"apiVersion": "authentication.k8s.io/v1", "kind": "TokenReview", "metadata": {},
               "spec": {"token": "T", "audiences": ["kubeclaw"]}, "status": status})
    }

    #[tokio::test]
    async fn the_review_posts_the_token_and_the_kubeclaw_audience_and_maps_the_answer() {
        let (client, seen) = mock(
            200,
            review_json(json!({
                "authenticated": true, "audiences": ["kubeclaw"],
                "user": {"username": "system:serviceaccount:acme:sa",
                         "extra": {"authentication.kubernetes.io/pod-name": ["p1"]}}
            })),
        );
        let out = K8sTokenReviewer::new(client)
            .review("THE-TOKEN")
            .await
            .unwrap();
        assert_eq!(
            out,
            ReviewOutcome::pod_bound_with("system:serviceaccount:acme:sa", "p1")
        );
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "exactly one apiserver call");
        let (method, path, body) = &seen[0];
        assert_eq!(
            (method.as_str(), path.as_str()),
            ("POST", "/apis/authentication.k8s.io/v1/tokenreviews")
        );
        assert_eq!(body["spec"]["token"], "THE-TOKEN");
        assert_eq!(
            body["spec"]["audiences"],
            json!(["kubeclaw"]),
            "spec.audiences is set so the apiserver checks it"
        );
    }

    #[tokio::test]
    async fn an_unauthenticated_answer_keeps_its_error_and_is_not_an_err() {
        let (client, _) = mock(
            200,
            review_json(json!({"authenticated": false, "error": "token has expired"})),
        );
        let out = K8sTokenReviewer::new(client).review("T").await.unwrap();
        assert!(!out.authenticated);
        assert_eq!(out.error.as_deref(), Some("token has expired"));
        assert!(out.audiences.is_empty() && out.username.is_none() && out.extra.is_empty());
    }

    #[tokio::test]
    async fn an_apiserver_failure_is_an_err_never_an_unauthenticated_outcome() {
        // A failed MEASUREMENT must not look like a verdict: the handler maps Err to 503 and never charges a bucket.
        for code in [401u16, 403, 500, 503] {
            let status = json!({"kind": "Status", "apiVersion": "v1", "metadata": {}, "status": "Failure",
                                "message": "denied", "reason": "Forbidden", "code": code});
            let (client, _) = mock(code, status);
            assert!(
                K8sTokenReviewer::new(client).review("T").await.is_err(),
                "{code}"
            );
        }
        // Positive control: a 200 with an authenticated answer is Ok.
        let (client, _) = mock(
            200,
            review_json(json!({"authenticated": true, "audiences": ["kubeclaw"]})),
        );
        assert!(
            K8sTokenReviewer::new(client)
                .review("T")
                .await
                .unwrap()
                .authenticated
        );
    }

    #[test]
    fn outcome_from_status_table() {
        assert_eq!(outcome_from_status(None), ReviewOutcome::default());
        let s = TokenReviewStatus {
            authenticated: Some(true),
            audiences: Some(vec!["kubeclaw".into(), "other".into()]),
            error: Some(String::new()),
            user: Some(UserInfo {
                username: Some("system:serviceaccount:a:b".into()),
                extra: Some(BTreeMap::from([(
                    "k".to_string(),
                    vec!["v1".to_string(), "v2".to_string()],
                )])),
                ..Default::default()
            }),
        };
        let o = outcome_from_status(Some(s));
        assert!(o.authenticated);
        assert_eq!(o.error, None, "an empty error string is no error");
        assert_eq!(o.audiences, ["kubeclaw", "other"]);
        assert_eq!(o.username.as_deref(), Some("system:serviceaccount:a:b"));
        assert_eq!(o.extra["k"], ["v1", "v2"]);
        // `authenticated` absent is false.
        assert!(!outcome_from_status(Some(TokenReviewStatus::default())).authenticated);
    }

    #[tokio::test]
    async fn the_fake_counts_calls_scripts_answers_and_trusting_rejects_alg_none() {
        use base64::Engine as _;
        let b64 = |v: &str| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v.as_bytes());
        let token = |alg: &str| {
            format!(
                "{}.{}.{}",
                b64(&format!(r#"{{"alg":"{alg}"}}"#)),
                b64(r#"{"sub":"system:serviceaccount:a:b"}"#),
                b64("s")
            )
        };
        let f = FakeTokenReviewer::trusting();
        assert_eq!(f.calls(), 0);
        let ok = f.review(&token("RS256")).await.unwrap();
        assert_eq!(ok, ReviewOutcome::pod_bound("system:serviceaccount:a:b"));
        let none = f.review(&token("none")).await.unwrap();
        assert!(
            !none.authenticated && none.error.is_some(),
            "an alg:none token is not authenticated"
        );
        assert_eq!(f.calls(), 2);
        let scripted = FakeTokenReviewer::new(|t| {
            if t == "boom" {
                Err(anyhow::anyhow!("apiserver down"))
            } else {
                Ok(ReviewOutcome::default())
            }
        });
        assert!(scripted.review("boom").await.is_err());
        assert!(scripted.review("fine").await.is_ok());
        assert_eq!(scripted.calls(), 2);
    }
}
