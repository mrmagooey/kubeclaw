//! A public entry whose every answer is denied answers 403 without moving `kubeclaw_broker_dns_denied_total` (only the
//! static variant counts). The counter is process-global, so this is the only test in its own binary. A positive control
//! in the same binary (a static route with a denied answer moves it by exactly 1) keeps the "unmoved" assertion from
//! passing on an absent metric line.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use kubeclaw_broker::catalog::{Catalog, CredentialId};
use kubeclaw_broker::decision::{decide, testkit, DecisionCtx, Mode, RequestMeta, Verdict};
use kubeclaw_broker::dynamic::HostMapResolver;
use kubeclaw_broker::secrets::{SecretError, SecretLocator, SecretStore, StoredSecret};
use kubeclaw_broker::token::KeyRing;

struct NoStore;

#[async_trait::async_trait]
impl SecretStore for NoStore {
    async fn get(&self, _r: &SecretLocator) -> Result<StoredSecret, SecretError> {
        Err(SecretError::Denied)
    }

    async fn put(&self, _r: &SecretLocator, _v: &StoredSecret) -> Result<u64, SecretError> {
        Err(SecretError::Denied)
    }

    async fn delete(&self, _r: &SecretLocator) -> Result<(), SecretError> {
        Err(SecretError::Denied)
    }
}

fn dns_denied_total() -> u64 {
    kubeclaw_broker::metrics::render_all()
        .lines()
        .find_map(|l| l.strip_prefix("kubeclaw_broker_dns_denied_total "))
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0)
}

#[tokio::test]
async fn public_all_denied_403_and_dns_counter_unmoved() {
    let catalog = Catalog::from_json(&serde_json::json!({"entries": [
        {"id": "p-denied", "public": {"hosts": ["api.pub.test"], "ports": [443]}},
        {"id": "s-denied", "host": "static.test", "port": 443, "position": "header", "base_url_envs": {}}
    ]}))
    .unwrap();
    let ring = KeyRing::generate("k1");
    let dns: HashMap<String, Vec<IpAddr>> = HashMap::from([
        (
            "api.pub.test".to_string(),
            vec!["127.0.0.1".parse().unwrap()],
        ),
        (
            "static.test".to_string(),
            vec!["127.0.0.1".parse().unwrap()],
        ),
    ]);
    let state = testkit::state_with_ranges(
        catalog.entries,
        &["10.96.0.0/12".parse().unwrap()],
        ring.clone(),
        Arc::new(HostMapResolver(dns)),
        Arc::new(NoStore),
    );
    let token = ring
        .mint(
            "job-1",
            "user:alice",
            &[CredentialId("p-denied".to_string())],
            Duration::from_secs(60),
            &kubeclaw_broker::ScopeClaim::Unscoped,
        )
        .unwrap();
    let mut headers = HeaderMap::new();
    headers.insert("x-kubeclaw-token", HeaderValue::from_str(&token).unwrap());
    let request = |target: &str| RequestMeta {
        mode: Mode::Path,
        method: Method::GET,
        target: target.to_string(),
        headers: headers.clone(),
        body: None,
        peer: None,
    };
    let ctx = DecisionCtx::new(&state);

    // Positive control: a static route whose every answer is denied moves the counter by exactly one.
    let before = dns_denied_total();
    match decide(&ctx, request("/s-denied/x")).await {
        Verdict::Deny(d) => assert_eq!(d.status, StatusCode::FORBIDDEN),
        Verdict::Allow(a) => panic!("expected a Deny, got {a:?}"),
    }
    assert_eq!(dns_denied_total(), before + 1, "the static variant counts");

    // The public route with every answer denied does not.
    let before = dns_denied_total();
    match decide(&ctx, request("/p-denied/api.pub.test/x")).await {
        Verdict::Deny(d) => assert_eq!(d.status, StatusCode::FORBIDDEN),
        Verdict::Allow(a) => panic!("expected a Deny, got {a:?}"),
    }
    assert_eq!(dns_denied_total(), before);
}
