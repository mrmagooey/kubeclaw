//! `KeyClient` (feature `fetch`): fetches the broker's `/keys` and refreshes the cache on an unknown key id.

use std::time::Duration;

use anyhow::Context;
use tokio::sync::RwLock;

use crate::claims::IdentityClaims;
use crate::verify::VerifyingKeyRing;

/// A cached [`VerifyingKeyRing`] that fetches `GET {broker_url}/keys` and refreshes itself when a token does not verify
/// (the broker rotated since the last fetch). There is no time-based refresh and no jitter.
///
/// ```no_run
/// use kubeclaw_capability_sdk::{bearer_token, KeyClient};
///
/// # async fn serve(authorization_header: &str) -> anyhow::Result<()> {
/// // At startup: blocks (retrying) until the broker answers `GET /keys`.
/// let keys = KeyClient::connect(reqwest::Client::new(), "http://kubeclaw-broker:8443").await;
///
/// // Per call: the token is the `Authorization: Bearer` value; the audience is this capability's registered name.
/// let token = bearer_token(authorization_header).ok_or_else(|| anyhow::anyhow!("no bearer token"))?;
/// let claims = keys.verify_with_refresh(token, "my-capability").await?;
/// println!("call for principal {}", claims.principal);
/// # Ok(()) }
/// ```
#[derive(Debug)]
pub struct KeyClient {
    http: reqwest::Client,
    broker_url: String,
    keys: RwLock<VerifyingKeyRing>,
}

impl KeyClient {
    /// A client with an EMPTY ring: every verification fails (and refreshes once) until a fetch succeeds.
    pub fn new(http: reqwest::Client, broker_url: impl Into<String>) -> Self {
        KeyClient {
            http,
            broker_url: broker_url.into(),
            keys: RwLock::new(VerifyingKeyRing::from_public_keys(std::iter::empty())),
        }
    }

    /// A client starting from `ring`, with a default HTTP client (tests).
    pub fn from_ring(ring: VerifyingKeyRing, broker_url: impl Into<String>) -> Self {
        KeyClient {
            http: reqwest::Client::new(),
            broker_url: broker_url.into(),
            keys: RwLock::new(ring),
        }
    }

    /// One `GET {broker_url}/keys`: no retry, so each caller keeps its own retry policy.
    pub async fn fetch(&self) -> anyhow::Result<VerifyingKeyRing> {
        let broker_url = &self.broker_url;
        let resp = self
            .http
            .get(format!("{broker_url}/keys"))
            .send()
            .await
            .with_context(|| format!("GET {broker_url}/keys failed"))?
            .error_for_status()
            .with_context(|| format!("GET {broker_url}/keys returned an error status"))?;
        resp.json::<VerifyingKeyRing>()
            .await
            .with_context(|| format!("{broker_url}/keys did not return a valid key set"))
    }

    /// The startup contract: retries [`fetch`](Self::fetch) with capped exponential backoff (500 ms doubling to 30 s), forever,
    /// logging each failure with `tracing::warn!`. A capability has no useful work before it holds a key set, and the broker
    /// legitimately might not be up yet, so a caller binds its listener only after this returns.
    pub async fn connect(http: reqwest::Client, broker_url: impl Into<String>) -> Self {
        let client = Self::new(http, broker_url);
        let mut backoff = Duration::from_millis(500);
        loop {
            match client.fetch().await {
                Ok(ring) => {
                    *client.keys.write().await = ring;
                    return client;
                }
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        "fetching verifying keys from broker failed at startup; retrying"
                    );
                    tokio::time::sleep(backoff).await;
                    backoff = std::cmp::min(backoff * 2, Duration::from_secs(30));
                }
            }
        }
    }

    /// Verifies `token` against the cached key set; on failure refreshes the cache exactly once and verifies exactly once
    /// more. A merely stale cache and a genuinely bad token look identical until the refresh is tried. A failed refresh
    /// keeps the stale cache; the second error is returned.
    pub async fn verify_with_refresh(
        &self,
        token: &str,
        expected_audience: &str,
    ) -> anyhow::Result<IdentityClaims> {
        let first_err = {
            let keys = self.keys.read().await;
            match keys.verify_identity(token, expected_audience) {
                Ok(claims) => return Ok(claims),
                Err(e) => e,
            }
        };
        tracing::warn!(error = %first_err, "identity verification failed against the cached key set; refreshing and retrying once");
        match self.fetch().await {
            Ok(fresh) => *self.keys.write().await = fresh,
            Err(e) => {
                tracing::warn!(error = %e, "refreshing verifying keys failed; retrying verification against the stale cache");
            }
        }
        let keys = self.keys.read().await;
        keys.verify_identity(token, expected_audience).map_err(|e| {
            tracing::warn!(error = %e, first_error = %first_err, "identity verification failed again after refresh");
            e
        })
    }

    /// A copy of the cached ring.
    pub async fn ring(&self) -> VerifyingKeyRing {
        self.keys.read().await.clone()
    }
}
