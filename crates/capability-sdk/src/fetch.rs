//! `KeyClient` (feature `fetch`): fetches the broker's `/keys` and refreshes the cache on an unknown key id.

use std::time::{Duration, Instant};

use anyhow::Context;
use tokio::sync::{Mutex, RwLock};

use crate::claims::IdentityClaims;
use crate::verify::{Purpose, VerifyError, VerifyingKeyRing};

/// The default per-request timeout of [`KeyClient::fetch`].
pub const DEFAULT_FETCH_TIMEOUT: Duration = Duration::from_secs(10);
/// The largest `/keys` body [`KeyClient::fetch`] reads (a key set is a few hundred bytes per key).
pub const MAX_KEYS_BODY_BYTES: usize = 1024 * 1024;
/// The default minimum time between two refresh fetches triggered by unknown key ids.
pub const DEFAULT_MIN_REFRESH_INTERVAL: Duration = Duration::from_secs(5);

/// A cached [`VerifyingKeyRing`] that fetches `GET {broker_url}/keys` and refreshes itself when a token names a key id the
/// cache does not hold (the broker rotated since the last fetch). There is no time-based refresh and no jitter.
///
/// A refresh happens ONLY for an unknown `kid`: a token that is merely expired, for another audience, of the wrong type or
/// purpose, forged, or not a JWT never causes a fetch, so a flood of bad tokens cannot be turned into a flood of requests
/// to the broker. Refreshes are single-flight (concurrent unknown-`kid` tokens share one fetch) and rate limited
/// ([`with_min_refresh_interval`](Self::with_min_refresh_interval), 5 s by default): within the interval a token with an
/// unknown `kid` is refused without a fetch.
///
/// ```no_run
/// use std::time::Duration;
/// use kubeclaw_capability_sdk::{bearer_token, KeyClient};
///
/// # async fn serve(authorization_header: &str) -> anyhow::Result<()> {
/// // Your own client: set timeouts so a hung broker cannot hang the capability.
/// let http = reqwest::Client::builder()
///     .connect_timeout(Duration::from_secs(5))
///     .timeout(Duration::from_secs(30))
///     .build()?;
/// // At startup: blocks (retrying) until the broker answers `GET /keys`.
/// let keys = KeyClient::connect(http, "http://kubeclaw-broker:8443").await;
///
/// // Per call: the token is the `Authorization: Bearer` value; the audience is this capability's registered name.
/// // `verify_with_refresh` is strict: it accepts an ordinary tool call (no `purpose`) and nothing else.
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
    /// Serialises refreshes (single-flight).
    refresh: Mutex<()>,
    /// When the last refresh attempt FINISHED (success or failure). Checked before queuing on `refresh`, so a flood of
    /// unknown-`kid` tokens after a recent attempt fails fast, and re-checked once the lock is held, so tokens that queued
    /// behind a slow fetch return without starting another.
    last_attempt: std::sync::Mutex<Option<Instant>>,
    min_refresh_interval: Duration,
    fetch_timeout: Duration,
}

impl KeyClient {
    /// A client with an EMPTY ring: every verification fails until a fetch succeeds (the first unknown-`kid` token triggers
    /// one).
    pub fn new(http: reqwest::Client, broker_url: impl Into<String>) -> Self {
        Self::from_ring_with(
            http,
            VerifyingKeyRing::from_public_keys(std::iter::empty()),
            broker_url.into(),
        )
    }

    /// A client starting from `ring`, with a default HTTP client (tests).
    pub fn from_ring(ring: VerifyingKeyRing, broker_url: impl Into<String>) -> Self {
        Self::from_ring_with(reqwest::Client::new(), ring, broker_url.into())
    }

    fn from_ring_with(http: reqwest::Client, ring: VerifyingKeyRing, broker_url: String) -> Self {
        KeyClient {
            http,
            broker_url,
            keys: RwLock::new(ring),
            refresh: Mutex::new(()),
            last_attempt: std::sync::Mutex::new(None),
            min_refresh_interval: DEFAULT_MIN_REFRESH_INTERVAL,
            fetch_timeout: DEFAULT_FETCH_TIMEOUT,
        }
    }

    /// The minimum time between the END of one refresh attempt and the start of the next (default [`DEFAULT_MIN_REFRESH_INTERVAL`]). A failed fetch counts: the
    /// broker is not retried sooner. `Duration::ZERO` disables the limit (tests).
    #[must_use]
    pub fn with_min_refresh_interval(mut self, interval: Duration) -> Self {
        self.min_refresh_interval = interval;
        self
    }

    /// The per-request timeout of [`fetch`](Self::fetch) (default [`DEFAULT_FETCH_TIMEOUT`]). A `timeout` set on a request
    /// overrides the one of the `reqwest::Client`.
    #[must_use]
    pub fn with_fetch_timeout(mut self, timeout: Duration) -> Self {
        self.fetch_timeout = timeout;
        self
    }

    /// One `GET {broker_url}/keys`: no retry, so each caller keeps its own retry policy. Bounded by the fetch timeout and
    /// [`MAX_KEYS_BODY_BYTES`]; an EMPTY key set is an error (it would make every token unverifiable).
    pub async fn fetch(&self) -> anyhow::Result<VerifyingKeyRing> {
        let broker_url = &self.broker_url;
        let mut resp = self
            .http
            .get(format!("{broker_url}/keys"))
            .timeout(self.fetch_timeout)
            .send()
            .await
            .with_context(|| format!("GET {broker_url}/keys failed"))?
            .error_for_status()
            .with_context(|| format!("GET {broker_url}/keys returned an error status"))?;
        if resp
            .content_length()
            .is_some_and(|n| n > MAX_KEYS_BODY_BYTES as u64)
        {
            anyhow::bail!("{broker_url}/keys response is larger than {MAX_KEYS_BODY_BYTES} bytes");
        }
        let mut body = Vec::new();
        while let Some(chunk) = resp
            .chunk()
            .await
            .with_context(|| format!("reading the {broker_url}/keys response failed"))?
        {
            if body.len() + chunk.len() > MAX_KEYS_BODY_BYTES {
                anyhow::bail!(
                    "{broker_url}/keys response is larger than {MAX_KEYS_BODY_BYTES} bytes"
                );
            }
            body.extend_from_slice(&chunk);
        }
        let ring: VerifyingKeyRing = serde_json::from_slice(&body)
            .with_context(|| format!("{broker_url}/keys did not return a valid key set"))?;
        anyhow::ensure!(
            !ring.is_empty(),
            "{broker_url}/keys returned an empty key set"
        );
        Ok(ring)
    }

    /// The startup contract: retries [`fetch`](Self::fetch) with capped exponential backoff (500 ms doubling to 30 s), forever,
    /// logging each failure with `tracing::warn!`. A capability has no useful work before it holds a key set, and the broker
    /// legitimately might not be up yet, so a caller binds its listener only after this returns.
    pub async fn connect(http: reqwest::Client, broker_url: impl Into<String>) -> Self {
        Self::new(http, broker_url).load().await
    }

    /// [`connect`](Self::connect) for an instance you already configured, for example with
    /// [`with_fetch_timeout`](Self::with_fetch_timeout): runs the same retry loop and returns `self` once a key set is held.
    ///
    /// ```no_run
    /// # async fn run(http: reqwest::Client, url: &str) {
    /// use kubeclaw_capability_sdk::KeyClient;
    /// use std::time::Duration;
    /// let keys = KeyClient::new(http, url).with_fetch_timeout(Duration::from_secs(5)).load().await;
    /// # let _ = keys;
    /// # }
    /// ```
    pub async fn load(self) -> Self {
        let client = self;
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
                    backoff = std::cmp::min(backoff.saturating_mul(2), Duration::from_secs(30));
                }
            }
        }
    }

    /// Verifies an ORDINARY TOOL CALL: a valid identity token for `expected_audience` that carries NO `purpose`
    /// (`VerifyingKeyRing::verify_call`). Tokens with a purpose (probe, lifecycle, task event) are refused; a capability
    /// that serves those hooks uses [`verify_purpose_with_refresh`](Self::verify_purpose_with_refresh).
    ///
    /// When the token names a `kid` the cache does not hold, the cache is refreshed (single-flight, rate limited, see the
    /// type docs) and verification is tried once more; any other failure is returned as it is, with no fetch. A failed
    /// refresh keeps the stale cache.
    pub async fn verify_with_refresh(
        &self,
        token: &str,
        expected_audience: &str,
    ) -> Result<IdentityClaims, VerifyError> {
        self.verify_refreshing(|keys| keys.verify_call(token, expected_audience))
            .await
    }

    /// Like [`verify_with_refresh`](Self::verify_with_refresh) but requires exactly `purpose` (a health probe, a lifecycle
    /// delivery or a task-completion delivery).
    pub async fn verify_purpose_with_refresh(
        &self,
        token: &str,
        expected_audience: &str,
        purpose: Purpose,
    ) -> Result<IdentityClaims, VerifyError> {
        self.verify_refreshing(|keys| keys.verify_purpose(token, expected_audience, purpose))
            .await
    }

    /// Like [`verify_with_refresh`](Self::verify_with_refresh) but accepts ANY `purpose` (`verify_identity`).
    ///
    /// UNSAFE FOR TOOL CALLS: a probe, lifecycle or task-event token is a valid identity token for the capability, so a
    /// handler that accepts any purpose and then runs a tool lets those tokens call tools. Use it only when the handler
    /// cannot know the purpose it needs at verify time and fences on `IdentityClaims::purpose`
    /// afterwards, as a proxy that fences by JSON-RPC body does (`reference/capability-auth-proxy`). A handler that parses the
    /// request first should choose [`verify_with_refresh`](Self::verify_with_refresh) or
    /// [`verify_purpose_with_refresh`](Self::verify_purpose_with_refresh) per request.
    pub async fn verify_any_purpose_with_refresh(
        &self,
        token: &str,
        expected_audience: &str,
    ) -> Result<IdentityClaims, VerifyError> {
        self.verify_refreshing(|keys| keys.verify_identity(token, expected_audience))
            .await
    }

    async fn verify_refreshing(
        &self,
        verify: impl Fn(&VerifyingKeyRing) -> Result<IdentityClaims, VerifyError>,
    ) -> Result<IdentityClaims, VerifyError> {
        let first_err = match verify(&*self.keys.read().await) {
            Ok(claims) => return Ok(claims),
            Err(e) => e,
        };
        let VerifyError::UnknownKid(kid) = &first_err else {
            tracing::debug!(error = %first_err, "identity token rejected");
            return Err(first_err);
        };
        self.refresh_for(kid).await;
        match verify(&*self.keys.read().await) {
            Ok(claims) => Ok(claims),
            Err(e) => {
                tracing::debug!(error = %e, kid = %kid, "identity token rejected after a key refresh");
                Err(e)
            }
        }
    }

    /// Fetches a fresh key set because a token named `kid`, unless an earlier caller already did (the ring holds `kid` once
    /// this caller gets the lock) or the last fetch was less than the minimum interval ago.
    async fn refresh_for(&self, kid: &str) {
        if self.recently_attempted() {
            tracing::debug!(
                kid,
                "unknown kid; not refreshing (minimum refresh interval not elapsed)"
            );
            return;
        }
        let _flight = self.refresh.lock().await;
        // Another caller may have fetched while this one queued (possibly for the full fetch timeout).
        if self.keys.read().await.contains_kid(kid) {
            return;
        }
        if self.recently_attempted() {
            tracing::debug!(
                kid,
                "unknown kid; not refreshing (minimum refresh interval not elapsed)"
            );
            return;
        }
        let result = self.fetch().await;
        // Stamped when the attempt ENDS, so waiters that queued behind a slow fetch see elapsed ~ 0 and do not fetch again.
        *self.last_attempt.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
        match result {
            Ok(fresh) => *self.keys.write().await = fresh,
            Err(e) => {
                tracing::warn!(error = %e, kid, "refreshing verifying keys failed; keeping the cached key set");
            }
        }
    }

    fn recently_attempted(&self) -> bool {
        self.last_attempt
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some_and(|at| at.elapsed() < self.min_refresh_interval)
    }

    /// A copy of the cached ring.
    pub async fn ring(&self) -> VerifyingKeyRing {
        self.keys.read().await.clone()
    }
}
