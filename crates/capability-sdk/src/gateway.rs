//! The gateway client (feature `gateway`): mint and refresh the task delegation of a task, and start, read, wait for, list and
//! cancel background agent runs under that task.
//!
//! A capability that holds a running task asks `POST {gateway}/v1/tasks/{external_id}/delegation` (authenticated with its own
//! service token) for a task delegation, then presents that delegation in the `x-kubeclaw-delegation` header of every
//! `/v1/agent-runs` call. [`TaskDelegation`] does the first part (cached, refreshed single-flight); [`AgentRuns`] does the second.
//! [`Tasks`] reads, extends and lists a capability's own tasks. [`Notices`] sends a short plain-text notice to a user who
//! switched notices on for the capability.
//! When the parent task is over, every call answers [`GatewayError::TaskEnded`]: stop, do not retry.

use std::fmt;
use std::sync::Mutex as StdMutex;
use std::time::Duration;

use reqwest::header::{HeaderName, HeaderValue, RETRY_AFTER};
use serde::de::DeserializeOwned;
use serde_json::{json, Map, Value};
use tokio::sync::Mutex;
use tokio::time::Instant;

/// The largest response body any gateway call reads.
pub const MAX_GATEWAY_BODY_BYTES: usize = 1024 * 1024;
/// The longest `wait` the gateway honours on a run read; longer requests are clamped to it.
pub const MAX_RUN_WAIT: Duration = Duration::from_secs(25);
/// Slack added to the wait for the per-request timeout of a long-poll read.
const WAIT_TIMEOUT_SLACK: Duration = Duration::from_secs(10);
/// A delegation is refreshed when less than this (or 20% of its lifetime, whichever is larger) is left.
const MIN_REMAINING: Duration = Duration::from_secs(60);
/// The longest error message kept in a [`GatewayError::Refused`].
const MAX_MESSAGE_CHARS: usize = 1024;
/// The header that carries a delegation (or, for the delegation route, the capability's service token).
const DELEGATION_HEADER: HeaderName = HeaderName::from_static("x-kubeclaw-delegation");

/// Errors of every gateway call.
#[derive(Debug)]
#[non_exhaustive]
pub enum GatewayError {
    /// 409 `task_not_running` or 401 `task_ended` from the delegation or from a run route: the parent task is over. Do not retry.
    TaskEnded,
    /// Any other non-2xx: HTTP status, the gateway's code (the text before the first `:` of the error message, for example
    /// `not_declared`) and the full message. 503 (`start_busy`, `database_busy`) and 409 `request_in_progress` arrive here and are
    /// safe to retry (with the same idempotency key for a start).
    Refused {
        /// The HTTP status.
        status: u16,
        /// The gateway's error code.
        code: String,
        /// The full error message (`<code>: <text>`).
        message: String,
    },
    /// 429 with `Retry-After` (seconds, default 1, never more than 60), for `concurrency_cap`, `capacity_reached`,
    /// `task_budget_exceeded` and `too_many_runs`. `task_budget_exceeded` is permanent (the task's nested-call budget is spent):
    /// do not retry it. A permit-pool `concurrency_cap` clears within about a second; `capacity_reached` and
    /// `too_many_runs` (both `Retry-After: 5`) clear when a run ends. A start refused for the parent's state (`too_many_runs`,
    /// `task_budget_exceeded`) spends no quota, but one refused for capacity can have spent tokens, so cap your retries.
    RateLimited {
        /// The gateway's error code (the text before the first `:` of the error message), empty when the body has none.
        code: String,
        /// How long the gateway asks the caller to wait.
        retry_after: Duration,
    },
    /// An empty-bodied 404 from a [`Tasks`] call: the task is not this capability's, does not exist, or was erased. The gateway
    /// does not say which. Only [`Tasks`] produces it.
    NotFound,
    /// A 400 `invalid_deadline` from [`Tasks::extend`], with the gateway's message. Only [`Tasks`] produces it.
    InvalidDeadline(String),
    /// An empty-bodied 404 from [`Notices::send`]: the user has no active grant for this capability, or is gone. The gateway
    /// does not say which. Only [`Notices`] produces it.
    NotGranted,
    /// Network, TLS, timeout or a malformed or oversized body.
    Transport(String),
}

impl fmt::Display for GatewayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GatewayError::TaskEnded => f.write_str("the task has ended"),
            GatewayError::Refused {
                status, message, ..
            } => write!(f, "the gateway refused the request ({status}): {message}"),
            GatewayError::RateLimited { code, retry_after } => write!(
                f,
                "the gateway is rate limiting ({code}): retry after {} s",
                retry_after.as_secs()
            ),
            GatewayError::NotFound => f.write_str(
                "the task is not yours, does not exist, or was erased: indistinguishable on purpose",
            ),
            GatewayError::InvalidDeadline(m) => write!(f, "invalid deadline: {m}"),
            GatewayError::NotGranted => f.write_str(
                "no active grant for this user, or the user is gone: indistinguishable on purpose; ask the user whether they still want notices",
            ),
            GatewayError::Transport(m) => write!(f, "gateway transport error: {m}"),
        }
    }
}

impl std::error::Error for GatewayError {}

fn transport(e: reqwest::Error) -> GatewayError {
    // Without the URL: it may carry an external id, and no error text may carry a credential.
    GatewayError::Transport(e.without_url().to_string())
}

fn malformed() -> GatewayError {
    GatewayError::Transport("malformed response body".to_string())
}

/// Refuses an empty task id before any request: it would address `/v1/tasks/` (the list) or `/v1/tasks//extend`.
fn non_empty_task_id(external_id: &str) -> Result<(), GatewayError> {
    if external_id.is_empty() {
        return Err(GatewayError::Transport(
            "the task id is empty (no request was sent)".to_string(),
        ));
    }
    Ok(())
}

/// Percent-encodes one path segment.
fn segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn secret_header(token: &str) -> Result<HeaderValue, GatewayError> {
    let mut v = HeaderValue::from_str(token)
        .map_err(|_| GatewayError::Transport("the token is not a valid header value".into()))?;
    v.set_sensitive(true);
    Ok(v)
}

/// Reads the body chunk by chunk, refusing more than [`MAX_GATEWAY_BODY_BYTES`].
async fn read_capped(mut resp: reqwest::Response) -> Result<Vec<u8>, GatewayError> {
    let too_large = || GatewayError::Transport("response body too large".to_string());
    if resp
        .content_length()
        .is_some_and(|n| n > MAX_GATEWAY_BODY_BYTES as u64)
    {
        return Err(too_large());
    }
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(transport)? {
        if body.len() + chunk.len() > MAX_GATEWAY_BODY_BYTES {
            return Err(too_large());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// The gateway's error message (`{"error": {"message": "<code>: <text>"}}`), or the raw body when it is not that shape.
fn error_message(body: &[u8]) -> String {
    let parsed = serde_json::from_slice::<Value>(body).ok().and_then(|v| {
        v.pointer("/error/message")
            .and_then(Value::as_str)
            .map(str::to_owned)
    });
    let text = parsed.unwrap_or_else(|| String::from_utf8_lossy(body).into_owned());
    text.chars().take(MAX_MESSAGE_CHARS).collect()
}

/// The longest `Retry-After` the SDK reports, whatever the header says.
const MAX_RETRY_AFTER_SECS: u64 = 60;

/// The longest `Retry-After` a [`Notices`] call reports: the notice budget is hourly.
const MAX_NOTICE_RETRY_AFTER_SECS: u64 = 3600;

fn retry_after(resp: &reqwest::Response, cap_secs: u64) -> Duration {
    let secs = resp
        .headers()
        .get(RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(1)
        .min(cap_secs);
    Duration::from_secs(secs)
}

/// Turns a non-2xx response into its [`GatewayError`]; `Retry-After` is reported up to `retry_cap_secs`.
async fn refusal_capped(resp: reqwest::Response, retry_cap_secs: u64) -> GatewayError {
    let status = resp.status().as_u16();
    let retry_after = retry_after(&resp, retry_cap_secs);
    let message = match read_capped(resp).await {
        Ok(body) => error_message(&body),
        Err(e) => return e,
    };
    let code = message.split(':').next().unwrap_or("").trim().to_string();
    if status == 429 {
        return GatewayError::RateLimited { code, retry_after };
    }
    if (status == 409 && code == "task_not_running") || (status == 401 && code == "task_ended") {
        return GatewayError::TaskEnded;
    }
    GatewayError::Refused {
        status,
        code,
        message,
    }
}

/// Sends the request and decodes a 2xx JSON body; returns the status with it.
async fn send_json<T: DeserializeOwned>(
    req: reqwest::RequestBuilder,
) -> Result<(u16, T), GatewayError> {
    send_json_capped(req, MAX_RETRY_AFTER_SECS).await
}

/// [`send_json`] with its own cap (in seconds) on the `Retry-After` of a refusal.
async fn send_json_capped<T: DeserializeOwned>(
    req: reqwest::RequestBuilder,
    retry_cap_secs: u64,
) -> Result<(u16, T), GatewayError> {
    let resp = req.send().await.map_err(transport)?;
    if !resp.status().is_success() {
        return Err(refusal_capped(resp, retry_cap_secs).await);
    }
    let status = resp.status().as_u16();
    let body = read_capped(resp).await?;
    let value = serde_json::from_slice(&body).map_err(|_| malformed())?;
    Ok((status, value))
}

#[derive(Debug, Clone)]
struct Cached {
    token: String,
    minted_at: Instant,
    ttl: Duration,
}

impl Cached {
    /// True while at least `max(60 s, 20% of the lifetime)` is left.
    fn fresh(&self) -> bool {
        let remaining = self.ttl.saturating_sub(self.minted_at.elapsed());
        remaining >= MIN_REMAINING.max(self.ttl / 5)
    }
}

/// A poisoned lock only means another thread panicked while holding it; the data is a plain value, so keep going.
fn lock<T>(m: &StdMutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// Mints and refreshes the Task-mode delegation of one task. Cheap to share (`&self`); refreshes are single-flight: concurrent
/// callers that find the delegation stale wait for one request and reuse its result.
///
/// The delegation is refreshed when less than 20% of its lifetime, or less than 60 seconds, is left, whichever is larger. A
/// `task_not_running` or `task_ended` answer is [`GatewayError::TaskEnded`]: it is never cached and never retried by this client,
/// but a later [`token`](Self::token) asks again.
///
/// A delegation with a lifetime of 60 s or less (the gateway mints one near the task deadline) is never considered fresh, so
/// every [`token`](Self::token) call mints a new one (one request at a time). A 401 from a run route drops the cached delegation
/// (it may have been revoked), so the next call mints a new one; after a rotated service token call
/// [`set_service_token`](Self::set_service_token) first.
pub struct TaskDelegation {
    http: reqwest::Client,
    gateway_url: String,
    external_id: String,
    service_token: StdMutex<String>,
    cached: StdMutex<Option<Cached>>,
    deadline_at: StdMutex<Option<String>>,
    /// Held across the refresh request (single-flight).
    refresh: Mutex<()>,
}

impl fmt::Debug for TaskDelegation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TaskDelegation")
            .field("gateway_url", &self.gateway_url)
            .field("external_id", &self.external_id)
            .finish_non_exhaustive()
    }
}

impl TaskDelegation {
    /// A delegation source for the task `external_id` of the capability that owns `service_token`. Nothing is fetched until the
    /// first [`token`](Self::token). Set connect and request timeouts on `http`: the refresh request uses them as they are.
    pub fn new(
        http: reqwest::Client,
        gateway_url: impl Into<String>,
        service_token: impl Into<String>,
        external_id: impl Into<String>,
    ) -> Self {
        TaskDelegation {
            http,
            gateway_url: gateway_url.into().trim_end_matches('/').to_string(),
            external_id: external_id.into(),
            service_token: StdMutex::new(service_token.into()),
            cached: StdMutex::new(None),
            deadline_at: StdMutex::new(None),
            refresh: Mutex::new(()),
        }
    }

    /// Replaces the service token used for the next refresh (the capability rotates its own service token).
    pub fn set_service_token(&self, service_token: impl Into<String>) {
        *lock(&self.service_token) = service_token.into();
    }

    /// The current delegation; refreshes (`POST {gateway_url}/v1/tasks/{external_id}/delegation`) when less than 20% of its
    /// lifetime or 60 s is left.
    pub async fn token(&self) -> Result<String, GatewayError> {
        if let Some(t) = self.fresh_token() {
            return Ok(t);
        }
        let _single_flight = self.refresh.lock().await;
        // A caller that queued behind another refresh reuses its result.
        if let Some(t) = self.fresh_token() {
            return Ok(t);
        }
        let minted = self.mint().await?;
        let token = minted.token.clone();
        *lock(&self.cached) = Some(minted);
        Ok(token)
    }

    /// Drops the cached delegation when it is `token`, the one the gateway refused with a 401, so the next [`token`](Self::token)
    /// mints a new one. A delegation another call refreshed in the meantime is kept.
    fn invalidate(&self, token: &str) {
        let mut cached = lock(&self.cached);
        if cached.as_ref().is_some_and(|c| c.token == token) {
            *cached = None;
        }
    }

    /// The task's deadline from the last delegation response (RFC 3339), if one was minted.
    pub fn deadline_at(&self) -> Option<String> {
        lock(&self.deadline_at).clone()
    }

    fn fresh_token(&self) -> Option<String> {
        lock(&self.cached)
            .as_ref()
            .filter(|c| c.fresh())
            .map(|c| c.token.clone())
    }

    async fn mint(&self) -> Result<Cached, GatewayError> {
        let service_token = lock(&self.service_token).clone();
        let url = format!(
            "{}/v1/tasks/{}/delegation",
            self.gateway_url,
            segment(&self.external_id)
        );
        let req = self
            .http
            .post(url)
            .header(DELEGATION_HEADER, secret_header(&service_token)?);
        let (_, view): (u16, Value) = send_json(req).await?;
        let token = view
            .get("delegation")
            .and_then(Value::as_str)
            .ok_or_else(malformed)?
            .to_string();
        let ttl = view
            .get("expires_in_seconds")
            .and_then(Value::as_u64)
            .ok_or_else(malformed)?;
        *lock(&self.deadline_at) = view
            .get("deadline_at")
            .and_then(Value::as_str)
            .map(str::to_owned);
        Ok(Cached {
            token,
            minted_at: Instant::now(),
            ttl: Duration::from_secs(ttl),
        })
    }
}

/// One task as the gateway reports it (`GET /v1/tasks/{id}` and each item of `GET /v1/tasks`). Members this version does not
/// know are ignored.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
#[non_exhaustive]
pub struct TaskState {
    /// The capability's own id for the task.
    pub external_id: String,
    /// `running`, `completed`, `failed`, `cancelled` or `timed_out` (a running task past its deadline reads `timed_out`).
    pub status: String,
    /// The deadline (RFC 3339).
    pub deadline_at: String,
    /// When the task ended (RFC 3339), if it has.
    pub ended_at: Option<String>,
    /// Why the task ended, if it has.
    pub end_reason: Option<String>,
    /// Who ended the task, if the gateway says: `user`, `operator`, `capability` (the capability cancelled its own task) or `system`.
    pub actor: Option<String>,
}

impl TaskState {
    /// True when the status string is `running`.
    pub fn is_running(&self) -> bool {
        self.status == "running"
    }

    /// True when the status string is `completed`, `failed`, `cancelled` or `timed_out`.
    pub fn is_over(&self) -> bool {
        matches!(
            self.status.as_str(),
            "completed" | "failed" | "cancelled" | "timed_out"
        )
    }
}

/// The query of [`Tasks::list`]; only the `Some` fields are sent.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct ListTasks {
    /// Only tasks with this effective status.
    pub status: Option<String>,
    /// Page size (1 to 500; the gateway defaults to 100).
    pub limit: Option<u32>,
    /// The `next_cursor` of the previous page.
    pub cursor: Option<String>,
}

/// One page of [`Tasks::list`], newest first.
#[derive(Debug, Clone, serde::Deserialize)]
#[non_exhaustive]
pub struct TaskPage {
    /// The tasks of this page.
    pub items: Vec<TaskState>,
    /// Pass back as [`ListTasks::cursor`] for the next page; `None` on the last page.
    pub next_cursor: Option<String>,
}

/// Reads, extends and lists the tasks of one capability (the capability that owns the service token). Cheap to share (`&self`).
/// Every call is one request: nothing is cached or retried.
pub struct Tasks {
    http: reqwest::Client,
    gateway_url: String,
    service_token: StdMutex<String>,
}

impl fmt::Debug for Tasks {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Tasks")
            .field("gateway_url", &self.gateway_url)
            .finish_non_exhaustive()
    }
}

/// Maps the shared refusal of a [`Tasks`] call: the empty 404 and the `invalid_deadline` 400 get their own variants.
fn tasks_error(e: GatewayError) -> GatewayError {
    match e {
        GatewayError::Refused {
            status: 404,
            code,
            message,
        } if code.is_empty() && message.is_empty() => GatewayError::NotFound,
        GatewayError::Refused {
            status: 400,
            code,
            message,
        } if code == "invalid_deadline" => GatewayError::InvalidDeadline(message),
        other => other,
    }
}

impl Tasks {
    /// A client of the capability that owns `service_token`. Set connect and request timeouts on `http`.
    pub fn new(
        http: reqwest::Client,
        gateway_url: impl Into<String>,
        service_token: impl Into<String>,
    ) -> Self {
        Tasks {
            http,
            gateway_url: gateway_url.into().trim_end_matches('/').to_string(),
            service_token: StdMutex::new(service_token.into()),
        }
    }

    /// Replaces the service token used for the next call (the capability rotates its own service token).
    pub fn set_service_token(&self, service_token: impl Into<String>) {
        *lock(&self.service_token) = service_token.into();
    }

    fn request(
        &self,
        method: reqwest::Method,
        rest: &str,
    ) -> Result<reqwest::RequestBuilder, GatewayError> {
        let token = lock(&self.service_token).clone();
        let url = format!("{}/v1/tasks{rest}", self.gateway_url);
        Ok(self
            .http
            .request(method, url)
            .header(DELEGATION_HEADER, secret_header(&token)?))
    }

    /// Reads one task (`GET /v1/tasks/{external_id}`). A task that is not this capability's, does not exist or was erased is
    /// [`GatewayError::NotFound`].
    pub async fn get(&self, external_id: &str) -> Result<TaskState, GatewayError> {
        non_empty_task_id(external_id)?;
        let req = self.request(reqwest::Method::GET, &format!("/{}", segment(external_id)))?;
        send_json(req).await.map(|(_, v)| v).map_err(tasks_error)
    }

    /// Moves the deadline of a running task to `deadline_seconds` after its creation (`POST /v1/tasks/{external_id}/extend`)
    /// and returns the new `deadline_at`. A deadline the gateway refuses is [`GatewayError::InvalidDeadline`]; a task that is
    /// over is [`GatewayError::TaskEnded`].
    pub async fn extend(
        &self,
        external_id: &str,
        deadline_seconds: u64,
    ) -> Result<String, GatewayError> {
        non_empty_task_id(external_id)?;
        let req = self
            .request(
                reqwest::Method::POST,
                &format!("/{}/extend", segment(external_id)),
            )?
            .json(&json!({"deadline_seconds": deadline_seconds}));
        let (_, view): (u16, Value) = send_json(req).await.map_err(tasks_error)?;
        view.get("deadline_at")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(malformed)
    }

    /// Cancels this capability's own running task (`POST /v1/tasks/{external_id}/cancel`) and returns the task as the read shows
    /// it. With a `reason` (1 to 200 characters, sent as given) the user is told why; without one the request has no body. A task
    /// that is over is [`GatewayError::TaskEnded`]; one that is not this capability's is [`GatewayError::NotFound`].
    pub async fn cancel(
        &self,
        external_id: &str,
        reason: Option<&str>,
    ) -> Result<TaskState, GatewayError> {
        non_empty_task_id(external_id)?;
        let mut req = self.request(
            reqwest::Method::POST,
            &format!("/{}/cancel", segment(external_id)),
        )?;
        if let Some(reason) = reason {
            req = req.json(&json!({"reason": reason}));
        }
        send_json(req).await.map(|(_, v)| v).map_err(tasks_error)
    }

    /// Lists this capability's tasks, newest first, one page at a time (`GET /v1/tasks`).
    pub async fn list(&self, query: &ListTasks) -> Result<TaskPage, GatewayError> {
        let mut pairs: Vec<(&str, String)> = Vec::new();
        if let Some(s) = &query.status {
            pairs.push(("status", s.clone()));
        }
        if let Some(l) = query.limit {
            pairs.push(("limit", l.to_string()));
        }
        if let Some(c) = &query.cursor {
            pairs.push(("cursor", c.clone()));
        }
        let req = self.request(reqwest::Method::GET, "")?.query(&pairs);
        send_json(req).await.map(|(_, v)| v).map_err(tasks_error)
    }
}

/// One notice for [`Notices::send`].
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Notice {
    /// The user's id: the canonical hyphenated UUID text.
    pub principal: String,
    /// The text to show the user (plain text; the gateway cleans and shortens it).
    pub text: String,
    /// Makes a retry of the same notice a no-op (1 to 128 printable ASCII characters). `None`: every call is a new notice.
    pub dedupe_key: Option<String>,
}

impl Notice {
    /// A notice for `principal` with `text` and no dedupe key.
    pub fn new(principal: impl Into<String>, text: impl Into<String>) -> Self {
        Notice {
            principal: principal.into(),
            text: text.into(),
            dedupe_key: None,
        }
    }

    /// Sets the dedupe key.
    pub fn with_dedupe_key(mut self, key: impl Into<String>) -> Self {
        self.dedupe_key = Some(key.into());
        self
    }
}

/// The gateway's answer to an accepted notice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum NoticeStatus {
    /// The notice was queued for delivery.
    Queued,
    /// A notice with the same dedupe key was already queued; nothing new was queued.
    Duplicate,
}

/// Sends notices to users who switched them on for one capability (the capability that owns the service token). Cheap to share
/// (`&self`). Every call is one request: nothing is cached, queued or retried.
pub struct Notices {
    http: reqwest::Client,
    gateway_url: String,
    service_token: StdMutex<String>,
}

impl fmt::Debug for Notices {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Notices")
            .field("gateway_url", &self.gateway_url)
            .finish_non_exhaustive()
    }
}

/// Maps the shared refusal of a [`Notices`] call: only the empty 404 gets its own variant.
fn notices_error(e: GatewayError) -> GatewayError {
    match e {
        GatewayError::Refused {
            status: 404,
            code,
            message,
        } if code.is_empty() && message.is_empty() => GatewayError::NotGranted,
        other => other,
    }
}

impl Notices {
    /// A client of the capability that owns `service_token`. Set connect and request timeouts on `http`.
    pub fn new(
        http: reqwest::Client,
        gateway_url: impl Into<String>,
        service_token: impl Into<String>,
    ) -> Self {
        Notices {
            http,
            gateway_url: gateway_url.into().trim_end_matches('/').to_string(),
            service_token: StdMutex::new(service_token.into()),
        }
    }

    /// Replaces the service token used for the next call (the capability rotates its own service token).
    pub fn set_service_token(&self, service_token: impl Into<String>) {
        *lock(&self.service_token) = service_token.into();
    }

    fn request(&self, notice: &Notice) -> Result<reqwest::RequestBuilder, GatewayError> {
        let token = lock(&self.service_token).clone();
        let mut body = Map::new();
        body.insert("principal".into(), json!(notice.principal));
        body.insert("text".into(), json!(notice.text));
        if let Some(key) = &notice.dedupe_key {
            body.insert("dedupe_key".into(), json!(key));
        }
        Ok(self
            .http
            .post(format!("{}/v1/notices", self.gateway_url))
            .header(DELEGATION_HEADER, secret_header(&token)?)
            .json(&Value::Object(body)))
    }

    /// Sends one notice (`POST /v1/notices`). An empty-bodied 404 is [`GatewayError::NotGranted`]; a 429 is
    /// [`GatewayError::RateLimited`] (the budget is per user and capability, so its `retry_after` is the gateway's, up to an
    /// hour); a 403 `not_declared`, a 400 `invalid_text` or `invalid_request_error`, and the `404 not_found` of a gateway that does not
    /// have the route (its body is not empty) are [`GatewayError::Refused`].
    pub async fn send(&self, notice: &Notice) -> Result<NoticeStatus, GatewayError> {
        let req = self.request(notice)?;
        let (_, view): (u16, Value) = send_json_capped(req, MAX_NOTICE_RETRY_AFTER_SECS)
            .await
            .map_err(notices_error)?;
        match view.get("status").and_then(Value::as_str) {
            Some("queued") => Ok(NoticeStatus::Queued),
            Some("duplicate") => Ok(NoticeStatus::Duplicate),
            _ => Err(malformed()),
        }
    }
}

/// The request of [`AgentRuns::start`].
#[derive(Debug, Clone, Default)]
pub struct StartRun {
    /// The agent profile to run.
    pub profile: String,
    /// The task text the agent receives.
    pub task: String,
    /// Attachment ids (sent only when not empty).
    pub attachments: Vec<String>,
    /// The run's deadline in seconds (sent only when set; the gateway caps it at the parent's deadline).
    pub deadline_seconds: Option<u64>,
    /// Derive it from the task's external id and the step, for example `format!("{external_id}:{step}")`: a retry with the same
    /// key returns the same run instead of starting another.
    pub idempotency_key: Option<String>,
    /// Lowers the profile's model-call limit for this run, 1 to 100 (sent only when set). A value above the profile's limit is
    /// refused with `invalid_max_iterations` ([`GatewayError::Refused`]); it can never raise the limit.
    pub max_iterations: Option<u32>,
}

/// The parent task of a run.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct ParentTaskRef {
    /// The task's internal id.
    pub id: String,
    /// The task's external id (the capability's own).
    pub external_id: String,
}

/// How a run's most recent approval request that is no longer pending ended ([`RunView::last_approval`]).
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct LastApproval {
    /// The approval request's id.
    pub id: String,
    /// `approved`, `denied`, `expired`, `cancelled`, or `refused` (the park was refused by a limit).
    pub outcome: String,
    /// When it was decided, or when it expired (RFC 3339).
    pub decided_at: String,
}

/// The run view. Unknown fields are kept in `extra`, so a newer coordinator never breaks an older SDK.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct RunView {
    /// The run id.
    pub id: String,
    /// The run status (`pending`, `running`, `completed`, `failed`, `cancelled`, `timed_out`, ...).
    pub status: String,
    /// True once the run will not change any more.
    pub terminal: bool,
    /// The agent profile.
    pub profile: String,
    /// Whether the run ended in error (absent until it ends).
    #[serde(default)]
    pub is_error: Option<bool>,
    /// Creation time (RFC 3339).
    pub created_at: String,
    /// Start time (RFC 3339), once started.
    #[serde(default)]
    pub started_at: Option<String>,
    /// End time (RFC 3339), once ended.
    #[serde(default)]
    pub ended_at: Option<String>,
    /// The run's deadline (RFC 3339).
    #[serde(default)]
    pub deadline_at: Option<String>,
    /// The parent task.
    pub parent_task: ParentTaskRef,
    /// How the run was started (`capability:<name>`).
    pub started_via: String,
    /// Model iterations so far.
    pub iterations: i64,
    /// Tool calls so far.
    pub tool_calls: i64,
    /// Model calls so far.
    pub model_calls: i64,
    /// Input tokens so far.
    pub input_tokens: i64,
    /// Output tokens so far.
    pub output_tokens: i64,
    /// The run's result text, once it has one.
    #[serde(default)]
    pub result: Option<String>,
    /// Where the result came from.
    #[serde(default)]
    pub result_source: Option<String>,
    /// The approval a `waiting` run is parked on (the user decides it; the engine never can). `None` unless `status` is `waiting`.
    #[serde(default)]
    pub pending_approval_id: Option<String>,
    /// How the run's most recent approval request that is no longer pending ended; `None` when there is none (or the coordinator is
    /// older than this field).
    #[serde(default)]
    pub last_approval: Option<LastApproval>,
    /// Fields this SDK version does not know.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// The answer of [`AgentRuns::start`].
#[derive(Debug, Clone)]
pub struct Started {
    /// The run.
    pub run: RunView,
    /// True on a 200 answer: the idempotency key matched an earlier start and this is that run.
    pub replayed: bool,
}

/// One page of [`AgentRuns::list`].
#[derive(Debug, Clone, serde::Deserialize)]
pub struct RunPage {
    /// The runs, newest first.
    pub items: Vec<RunView>,
    /// Pass it as [`ListRuns::cursor`] for the next page; `None` on the last page.
    #[serde(default)]
    pub next_cursor: Option<String>,
}

/// The answer of [`AgentRuns::cancel`].
#[derive(Debug, Clone)]
pub struct Cancelled {
    /// The run.
    pub run: RunView,
    /// True when the run had already ended (a 200 answer).
    pub already_ended: bool,
}

/// The query of [`AgentRuns::list`].
#[derive(Debug, Clone, Default)]
pub struct ListRuns {
    /// Only runs with this status.
    pub status: Option<String>,
    /// Page size (1 to 500; the gateway defaults to 100).
    pub limit: Option<u32>,
    /// The `next_cursor` of the previous page.
    pub cursor: Option<String>,
}

/// Starts, reads, waits for, lists and cancels the background agent runs of one task. Every call takes the task's
/// [`TaskDelegation`] and gets the current delegation from it.
#[derive(Debug, Clone)]
pub struct AgentRuns {
    http: reqwest::Client,
    gateway_url: String,
}

impl AgentRuns {
    /// A client for `{gateway_url}/v1/agent-runs`. Set timeouts on `http`; this client only adds one for long-poll reads.
    pub fn new(http: reqwest::Client, gateway_url: impl Into<String>) -> Self {
        AgentRuns {
            http,
            gateway_url: gateway_url.into().trim_end_matches('/').to_string(),
        }
    }

    fn url(&self, rest: &str) -> String {
        format!("{}/v1/agent-runs{rest}", self.gateway_url)
    }

    /// Sends a run-route request and decodes a 2xx JSON body; a 401 drops the delegation's cache.
    async fn send<T: DeserializeOwned>(
        &self,
        delegation: &TaskDelegation,
        (req, token): (reqwest::RequestBuilder, String),
    ) -> Result<(u16, T), GatewayError> {
        let result = send_json(req).await;
        if matches!(result, Err(GatewayError::Refused { status: 401, .. })) {
            delegation.invalidate(&token);
        }
        result
    }

    async fn authed(
        &self,
        delegation: &TaskDelegation,
        req: reqwest::RequestBuilder,
    ) -> Result<(reqwest::RequestBuilder, String), GatewayError> {
        let token = delegation.token().await?;
        Ok((req.header(DELEGATION_HEADER, secret_header(&token)?), token))
    }

    /// Starts a background run (`POST /v1/agent-runs` with `background: true`). 202 is a new run; 200 is the replay of an earlier
    /// start with the same idempotency key ([`Started::replayed`]).
    pub async fn start(
        &self,
        delegation: &TaskDelegation,
        req: &StartRun,
    ) -> Result<Started, GatewayError> {
        let mut body = json!({"background": true, "profile": req.profile, "task": req.task});
        if !req.attachments.is_empty() {
            body["attachments"] = json!(req.attachments);
        }
        if let Some(s) = req.deadline_seconds {
            body["deadline_seconds"] = json!(s);
        }
        if let Some(n) = req.max_iterations {
            body["max_iterations"] = json!(n);
        }
        let mut builder = self.http.post(self.url("")).json(&body);
        if let Some(key) = &req.idempotency_key {
            builder = builder.header("Idempotency-Key", key);
        }
        let builder = self.authed(delegation, builder).await?;
        let (status, run): (u16, RunView) = self.send(delegation, builder).await?;
        Ok(Started {
            run,
            replayed: status == 200,
        })
    }

    /// Reads a run. `wait`: `None` or zero returns at once; otherwise the gateway holds the request up to that long (clamped to
    /// 25 s) and returns when the run is terminal or when it enters `waiting` (a run parked on an approval). Check
    /// [`RunView::status`] and [`RunView::terminal`], and ask again when the run is neither. A run that is already `waiting`
    /// when the request arrives is not an early return: the wait holds until it is terminal, parks again, or the time is up.
    pub async fn get(
        &self,
        delegation: &TaskDelegation,
        id: &str,
        wait: Option<Duration>,
    ) -> Result<RunView, GatewayError> {
        let mut builder = self.http.get(self.url(&format!("/{}", segment(id))));
        if let Some(w) = wait.filter(|w| !w.is_zero()) {
            let clamped = w.min(MAX_RUN_WAIT);
            // Whole seconds, at least one for a non-zero wait.
            let secs = clamped.as_secs() + u64::from(clamped.subsec_nanos() > 0);
            builder = builder
                .query(&[("wait", secs)])
                .timeout(clamped + WAIT_TIMEOUT_SLACK);
        }
        let builder = self.authed(delegation, builder).await?;
        Ok(self.send::<RunView>(delegation, builder).await?.1)
    }

    /// Lists the task's runs, newest first, one page at a time.
    pub async fn list(
        &self,
        delegation: &TaskDelegation,
        query: &ListRuns,
    ) -> Result<RunPage, GatewayError> {
        let mut pairs: Vec<(&str, String)> = Vec::new();
        if let Some(s) = &query.status {
            pairs.push(("status", s.clone()));
        }
        if let Some(l) = query.limit {
            pairs.push(("limit", l.to_string()));
        }
        if let Some(c) = &query.cursor {
            pairs.push(("cursor", c.clone()));
        }
        let builder = self.http.get(self.url("")).query(&pairs);
        let builder = self.authed(delegation, builder).await?;
        Ok(self.send::<RunPage>(delegation, builder).await?.1)
    }

    /// Cancels a run (`POST /v1/agent-runs/{id}/cancel`). 202 is a cancellation; 200 means the run had already ended
    /// ([`Cancelled::already_ended`]).
    pub async fn cancel(
        &self,
        delegation: &TaskDelegation,
        id: &str,
    ) -> Result<Cancelled, GatewayError> {
        let builder = self
            .http
            .post(self.url(&format!("/{}/cancel", segment(id))));
        let builder = self.authed(delegation, builder).await?;
        let (status, run): (u16, RunView) = self.send(delegation, builder).await?;
        Ok(Cancelled {
            run,
            already_ended: status == 200,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalidate_keeps_a_delegation_refreshed_since_the_refused_one() {
        let d = TaskDelegation::new(reqwest::Client::new(), "http://x", "svc", "job-1");
        let cached = |token: &str| Cached {
            token: token.into(),
            minted_at: Instant::now(),
            ttl: Duration::from_secs(900),
        };
        *lock(&d.cached) = Some(cached("new"));
        d.invalidate("old");
        assert_eq!(
            d.fresh_token().as_deref(),
            Some("new"),
            "a newer token stays"
        );
        d.invalidate("new");
        assert!(d.fresh_token().is_none(), "the refused token is dropped");
    }

    fn state(status: &str) -> TaskState {
        TaskState {
            external_id: "a".into(),
            status: status.into(),
            deadline_at: "2026-12-27T10:00:00+00:00".into(),
            ended_at: None,
            end_reason: None,
            actor: None,
        }
    }

    #[test]
    fn task_state_helpers_use_the_status_string_only() {
        for (status, running, over) in [
            ("running", true, false),
            ("completed", false, true),
            ("failed", false, true),
            ("cancelled", false, true),
            ("timed_out", false, true),
            ("paused", false, false),
            ("", false, false),
        ] {
            let t = state(status);
            assert_eq!((t.is_running(), t.is_over()), (running, over), "{status}");
        }
    }

    #[test]
    fn tasks_error_maps_only_the_empty_404_and_invalid_deadline() {
        let refused = |status: u16, code: &str, message: &str| GatewayError::Refused {
            status,
            code: code.into(),
            message: message.into(),
        };
        assert!(matches!(
            tasks_error(refused(404, "", "")),
            GatewayError::NotFound
        ));
        assert!(matches!(
            tasks_error(refused(404, "not_found", "not_found: x")),
            GatewayError::Refused { status: 404, .. }
        ));
        match tasks_error(refused(400, "invalid_deadline", "invalid_deadline: bad")) {
            GatewayError::InvalidDeadline(m) => assert_eq!(m, "invalid_deadline: bad"),
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            tasks_error(refused(
                400,
                "invalid_request_error",
                "invalid_request_error: x"
            )),
            GatewayError::Refused { status: 400, .. }
        ));
        assert!(matches!(
            tasks_error(GatewayError::TaskEnded),
            GatewayError::TaskEnded
        ));
    }

    #[test]
    fn the_service_token_header_is_sensitive_and_absent_from_debug() {
        let t = Tasks::new(reqwest::Client::new(), "http://x/", "tok-SECRET-1");
        let req = t
            .request(reqwest::Method::GET, "/a")
            .unwrap()
            .build()
            .unwrap();
        let v = req.headers().get("x-kubeclaw-delegation").unwrap();
        assert!(v.is_sensitive());
        assert_eq!(req.url().as_str(), "http://x/v1/tasks/a");
        assert!(req.url().query().is_none());
        assert!(!format!("{t:?}").contains("SECRET"));
        t.set_service_token("tok-SECRET-2");
        let req = t
            .request(reqwest::Method::GET, "")
            .unwrap()
            .build()
            .unwrap();
        assert_eq!(
            req.headers().get("x-kubeclaw-delegation").unwrap(),
            "tok-SECRET-2"
        );
    }

    #[test]
    fn notices_error_maps_only_the_empty_404() {
        let refused = |status, code: &str, message: &str| GatewayError::Refused {
            status,
            code: code.into(),
            message: message.into(),
        };
        assert!(matches!(
            notices_error(refused(404, "", "")),
            GatewayError::NotGranted
        ));
        assert!(matches!(
            notices_error(refused(404, "not_found", "not_found: x")),
            GatewayError::Refused { status: 404, .. }
        ));
        assert!(matches!(
            notices_error(refused(400, "invalid_text", "invalid_text: x")),
            GatewayError::Refused { status: 400, .. }
        ));
        assert!(matches!(
            notices_error(refused(403, "not_declared", "not_declared: x")),
            GatewayError::Refused { status: 403, .. }
        ));
    }

    #[test]
    fn the_notices_token_header_is_sensitive_and_absent_from_debug_and_the_url() {
        let n = Notices::new(reqwest::Client::new(), "http://x/", "tok-SECRET-1");
        let req = n.request(&Notice::new("p", "t")).unwrap().build().unwrap();
        assert!(req
            .headers()
            .get("x-kubeclaw-delegation")
            .unwrap()
            .is_sensitive());
        assert_eq!(req.url().as_str(), "http://x/v1/notices");
        assert!(req.url().query().is_none());
        assert!(!format!("{n:?}").contains("SECRET"));
        assert!(!GatewayError::NotGranted.to_string().contains("SECRET"));
        n.set_service_token("tok-SECRET-2");
        let req = n.request(&Notice::new("p", "t")).unwrap().build().unwrap();
        assert_eq!(
            req.headers().get("x-kubeclaw-delegation").unwrap(),
            "tok-SECRET-2"
        );
    }
}
