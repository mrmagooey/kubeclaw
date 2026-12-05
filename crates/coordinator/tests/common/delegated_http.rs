//! Helpers of the delegated-access read tests (docs/specs/2026-12-05-v2-delegated-access.md): grants written straight through the
//! store (the operator routes are `tests/access_grants.rs`' business), plain HTTP reads, API keys and a server-sent-events reader.

use std::time::Duration;

use kubeclaw_store::access_grant::{self, CreateOutcome, NewGrant, Scope};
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
pub async fn api_key(addr: std::net::SocketAddr, session: &str, username: &str) -> String {
    let r = reqwest::Client::new()
        .post(format!("http://{addr}/admin/users/{username}/api-keys"))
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

/// Server-sent events off a response body.
pub struct Sse {
    resp: reqwest::Response,
    buf: String,
}

pub struct Frame {
    pub name: String,
    pub data: Value,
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
        let mut req = reqwest::Client::new()
            .get(format!("http://{addr}{path}"))
            .bearer_auth(token);
        if let Some(id) = last_event_id {
            req = req.header("Last-Event-ID", id);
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

    async fn raw(&mut self, wait: Duration) -> Option<String> {
        loop {
            if let Some(at) = self.buf.find("\n\n") {
                let frame = self.buf[..at].to_string();
                self.buf.drain(..at + 2);
                return Some(frame);
            }
            match tokio::time::timeout(wait, self.resp.chunk()).await {
                Ok(Ok(Some(chunk))) => self.buf.push_str(&String::from_utf8_lossy(&chunk)),
                _ => return None,
            }
        }
    }

    /// The next non-comment frame within `wait`.
    pub async fn try_next(&mut self, wait: Duration) -> Option<Frame> {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            let frame = self.raw(left).await?;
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
            return Some(Frame {
                name: field("event:").unwrap_or_default(),
                data: serde_json::from_str(&data).unwrap(),
            });
        }
    }

    pub async fn next(&mut self) -> Frame {
        self.try_next(Duration::from_secs(30))
            .await
            .expect("the stream ended")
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
