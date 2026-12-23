//! Helpers of the delegated-access read tests (docs/specs/2026-12-05-v2-delegated-access.md): grants written straight through the
//! store (the operator routes are `tests/access_grants.rs`' business), plain HTTP reads, API keys and a server-sent-events reader.

use std::time::Duration;

use kubeclaw_store::access_grant::{self, CreateOutcome, NewGrant, Scope};
use kubeclaw_store::agent_run::{self, NewRun, RunStatus, StartedBy};
use kubeclaw_store::registry::{self, API_CHANNEL_INSTANCE};
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

pub async fn uid(pool: &PgPool, name: &str) -> Uuid {
    sqlx::query_scalar(r#"SELECT id FROM "user" WHERE username = $1"#)
        .bind(name)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// An active grant of `scopes` from `target` to `delegate`, created on behalf of `by` (any existing user); the grant id.
pub async fn grant(
    pool: &PgPool,
    delegate: &str,
    target: &str,
    scopes: &[Scope],
    by: &str,
) -> Uuid {
    let new = NewGrant {
        delegate_id: uid(pool, delegate).await,
        target_id: uid(pool, target).await,
        scopes: scopes.to_vec(),
        granted_by: uid(pool, by).await,
        reason: "team lead".into(),
        expires_at: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
    };
    match access_grant::create(pool, &new).await.unwrap() {
        CreateOutcome::Created(g) => g.id,
        other => panic!("grant refused: {other:?}"),
    }
}

/// The id of the active grant from `target` to `delegate`.
pub async fn grant_id_of(pool: &PgPool, delegate: &str, target: &str) -> Uuid {
    sqlx::query_scalar("SELECT id FROM access_grant WHERE delegate_id = $1 AND target_id = $2 AND revoked_at IS NULL")
        .bind(uid(pool, delegate).await)
        .bind(uid(pool, target).await)
        .fetch_one(pool)
        .await
        .unwrap()
}

pub async fn revoke(pool: &PgPool, id: Uuid, by: &str) {
    assert!(access_grant::revoke(pool, id, uid(pool, by).await)
        .await
        .unwrap()
        .is_some());
}

/// Moves a grant's expiry into the past (its creation with it, so the row stays valid).
pub async fn expire(pool: &PgPool, id: Uuid) {
    sqlx::query("UPDATE access_grant SET created_at = now() - interval '2 hours', expires_at = now() - interval '1 hour' WHERE id = $1")
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
}

pub async fn get(addr: std::net::SocketAddr, token: &str, path: &str) -> (u16, Value) {
    let r = reqwest::Client::new()
        .get(format!("http://{addr}{path}"))
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
}

/// A `kcak_` key of `username`, created through that user's own session.
pub async fn api_key(addr: std::net::SocketAddr, session: &str, _username: &str) -> String {
    let r = reqwest::Client::new()
        .post(format!("http://{addr}/v1/api-keys"))
        .bearer_auth(session)
        .json(&json!({"name": "k", "approvals": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);
    r.json::<Value>().await.unwrap()["key"]
        .as_str()
        .unwrap()
        .to_string()
}

/// The name of the API key a parked run was started with ([`park_run_rows`]).
pub const PARKED_KEY_NAME: &str = "ci-bot-key";

/// A run of `owner` parked on an approval, written the way the park transaction leaves it: a `waiting` API run with `parked_call`
/// (carrying `marker` as its canonical arguments) started by an API key, and the pending parked `approval_request` linked to it.
/// Returns `(run id, approval id)`.
pub async fn park_run_rows(pool: &PgPool, owner: &str, marker: &str) -> (Uuid, Uuid) {
    let approval = Uuid::new_v4();
    let (run, principal) = parked_run(pool, owner, approval, marker).await;
    let mut conn = pool.acquire().await.unwrap();
    kubeclaw_store::approval_request::insert_in(
        &mut conn,
        &parked_request(principal, approval),
        Some(run),
        true,
        None,
    )
    .await
    .unwrap();
    (run, approval)
}

/// A `waiting` API run of `owner` parked on `approval`, with no approval row yet. Returns `(run id, owner id)`.
async fn parked_run(pool: &PgPool, owner: &str, approval: Uuid, marker: &str) -> (Uuid, Uuid) {
    registry::ensure_api_channel(pool).await.unwrap();
    let principal = uid(pool, owner).await;
    let conv: Uuid = sqlx::query_scalar(
        "INSERT INTO conversation (channel_instance_id, conversation_ref, owner_principal) VALUES ($1, $2, $3) RETURNING id",
    )
    .bind(API_CHANNEL_INSTANCE)
    .bind(Uuid::new_v4().to_string())
    .bind(principal)
    .fetch_one(pool)
    .await
    .unwrap();
    let run = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO task (id, source, capability, external_id, external_key, principal, channel_instance_id, \
            conversation_ref, conversation_id, origin_turn_id, description, status, deadline_at) \
         VALUES ($1, 'agent', 'general', $2, $2, $3, $4, 'ref', $5, 't1', 'subagent', 'running', now() + interval '1 hour')",
    )
    .bind(run)
    .bind(format!("agent:{run}"))
    .bind(principal)
    .bind(API_CHANNEL_INSTANCE)
    .bind(conv)
    .execute(pool)
    .await
    .unwrap();
    let new = NewRun {
        id: Some(run),
        profile: "general".into(),
        mode: "background".into(),
        principal,
        conversation_id: conv,
        channel_instance_id: API_CHANNEL_INSTANCE.into(),
        conversation_ref: "ref".into(),
        parent_turn_id: "t1".into(),
        parent_tool_use_id: "tu1".into(),
        task_id: Some(run),
        status: RunStatus::Pending,
        profile_snapshot: json!({"name": "general"}),
        effective_tools: json!([]),
        model: None,
        task_text: "do the thing".into(),
        chain_depth: 0,
        attachments: vec![],
        started_by: StartedBy::Api,
        started_via: None,
        approval_reachable: true,
        run_depth: 0,
        parent_run_id: None,
        api_key: None,
    };
    agent_run::insert(pool, &new, Uuid::new_v4(), Duration::from_secs(60), None)
        .await
        .unwrap();
    let parked_call = json!({
        "approval_id": approval.to_string(),
        "tool": "mail__send",
        "canonical_args": format!("{{\"to\":\"{marker}\"}}"),
    });
    sqlx::query(
        "UPDATE agent_run SET status = 'waiting', owner_instance = NULL, lease_until = NULL, parked_call = $2, approvals = 1, \
            api_key_id = $3, api_key_name = $4 WHERE id = $1",
    )
    .bind(run)
    .bind(parked_call)
    .bind(Uuid::new_v4())
    .bind(PARKED_KEY_NAME)
    .execute(pool)
    .await
    .unwrap();
    (run, principal)
}

/// The refused request of a capability run's park, born terminal beside a parked `owner` run: the approval id. Never pending, no event.
pub async fn refused_row(pool: &PgPool, owner: &str, resolution: &str) -> Uuid {
    let approval = Uuid::new_v4();
    let (run, principal) = parked_run(pool, owner, approval, "refused-marker").await;
    let mut conn = pool.acquire().await.unwrap();
    kubeclaw_store::approval_request::insert_refused_in(
        &mut conn,
        &parked_request(principal, approval),
        run,
        resolution,
    )
    .await
    .unwrap();
    approval
}

fn parked_request(
    principal: Uuid,
    approval: Uuid,
) -> kubeclaw_store::approval_request::NewApproval {
    kubeclaw_store::approval_request::NewApproval {
        id: approval,
        principal,
        turn_id: "t1".into(),
        channel_instance: API_CHANNEL_INSTANCE.into(),
        conversation_ref: "ref".into(),
        tool: "mail__send".into(),
        source: json!({"kind": "capability"}),
        reasons: json!([]),
        rewritten_by: None,
        arguments_sha256: "ef".repeat(32),
        rationale: None,
        expires_at: chrono::Utc::now() + chrono::Duration::minutes(5),
        required_resources: None,
        channel_code_hash: None,
        owner_subject: None,
    }
}

/// Server-sent events off a response body.
pub struct Sse {
    resp: reqwest::Response,
    buf: String,
}

/// What a read of the stream found.
pub enum Next {
    Frame(Frame),
    Timeout,
    Closed,
}

enum Raw {
    Frame(String),
    Timeout,
    Closed,
}

pub struct Frame {
    pub name: String,
    pub data: Value,
    /// The frame's `id:` (data frames have one, control frames do not).
    pub id: Option<String>,
}

impl Sse {
    pub async fn open(
        addr: std::net::SocketAddr,
        token: &str,
        path: &str,
    ) -> Result<Sse, (u16, Value)> {
        Sse::open_from(addr, token, path, None).await
    }

    /// [`Sse::open`] with a `Last-Event-ID`.
    pub async fn open_from(
        addr: std::net::SocketAddr,
        token: &str,
        path: &str,
        last_event_id: Option<&str>,
    ) -> Result<Sse, (u16, Value)> {
        Sse::open_from_bytes(addr, token, path, last_event_id.map(str::as_bytes)).await
    }

    /// [`Sse::open_from`] with a `Last-Event-ID` of arbitrary bytes (a crafted header: non-ASCII, huge).
    pub async fn open_from_bytes(
        addr: std::net::SocketAddr,
        token: &str,
        path: &str,
        last_event_id: Option<&[u8]>,
    ) -> Result<Sse, (u16, Value)> {
        let mut req = reqwest::Client::new()
            .get(format!("http://{addr}{path}"))
            .bearer_auth(token);
        if let Some(id) = last_event_id {
            req = req.header(
                "Last-Event-ID",
                reqwest::header::HeaderValue::from_bytes(id).expect("a header value"),
            );
        }
        let resp = req.send().await.unwrap();
        if resp.status() != 200 {
            let status = resp.status().as_u16();
            return Err((status, resp.json().await.unwrap_or(Value::Null)));
        }
        Ok(Sse {
            resp,
            buf: String::new(),
        })
    }

    async fn raw(&mut self, wait: Duration) -> Raw {
        loop {
            if let Some(at) = self.buf.find("\n\n") {
                let frame = self.buf[..at].to_string();
                self.buf.drain(..at + 2);
                return Raw::Frame(frame);
            }
            match tokio::time::timeout(wait, self.resp.chunk()).await {
                Ok(Ok(Some(chunk))) => self.buf.push_str(&String::from_utf8_lossy(&chunk)),
                Ok(Ok(None)) | Ok(Err(_)) => return Raw::Closed,
                Err(_) => return Raw::Timeout,
            }
        }
    }

    /// The next non-comment frame within `wait`: a frame, a timeout, or the end (or an error) of the stream.
    pub async fn poll_next(&mut self, wait: Duration) -> Next {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            let frame = match self.raw(left).await {
                Raw::Frame(f) => f,
                Raw::Timeout => return Next::Timeout,
                Raw::Closed => return Next::Closed,
            };
            if frame.starts_with(':') {
                continue;
            }
            let field = |n: &str| {
                frame
                    .lines()
                    .find_map(|l| l.strip_prefix(n))
                    .map(|s| s.trim().to_string())
            };
            let data = field("data:").unwrap_or_default();
            return Next::Frame(Frame {
                name: field("event:").unwrap_or_default(),
                id: field("id:"),
                data: serde_json::from_str(&data).unwrap(),
            });
        }
    }

    /// The next frame, which must arrive: a timeout and a closed stream are different failures.
    pub async fn next(&mut self) -> Frame {
        match self.poll_next(Duration::from_secs(30)).await {
            Next::Frame(f) => f,
            Next::Timeout => panic!("no frame within 30 s (the stream is still open)"),
            Next::Closed => panic!("the stream ended"),
        }
    }

    /// Like [`Sse::keepalives`], but returns the frames that arrived meanwhile. A keepalive that begins after the call is queued behind
    /// everything the server had already queued, so the frames returned are all it sent before then (an ordering barrier, not a duration).
    pub async fn keepalives_recording(&mut self, n: usize) -> Vec<Frame> {
        let (mut seen, mut frames) = (0, Vec::new());
        while seen < n {
            match self.raw(Duration::from_secs(30)).await {
                Raw::Frame(f) if f.starts_with(':') => seen += 1,
                Raw::Frame(f) => {
                    let field = |k: &str| {
                        f.lines()
                            .find_map(|l| l.strip_prefix(k))
                            .map(|s| s.trim().to_string())
                    };
                    frames.push(Frame {
                        name: field("event:").unwrap_or_default(),
                        id: field("id:"),
                        data: serde_json::from_str(&field("data:").unwrap_or_default()).unwrap(),
                    });
                }
                Raw::Timeout => panic!("no keepalive within 30 s"),
                Raw::Closed => panic!("the stream ended"),
            }
        }
        frames
    }

    /// Waits for `n` keepalive comments: a keepalive tick that began after this call has reloaded the stream's grants.
    pub async fn keepalives(&mut self, n: usize) {
        let mut seen = 0;
        while seen < n {
            match self.raw(Duration::from_secs(30)).await {
                Raw::Frame(f) if f.starts_with(':') => seen += 1,
                Raw::Frame(_) => {}
                Raw::Timeout => panic!("no keepalive within 30 s"),
                Raw::Closed => panic!("the stream ended"),
            }
        }
    }

    /// Whether the server closed the stream within `wait` (comments and frames are consumed).
    pub async fn closed_within(&mut self, wait: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                return false;
            }
            match tokio::time::timeout(left, self.resp.chunk()).await {
                Ok(Ok(Some(_))) => continue,
                Ok(_) => return true,
                Err(_) => return false,
            }
        }
    }
}
