//! The signal bus channels and the dedicated LISTEN connection (docs/specs/2026-12-11-v2-coordinator-ha.md HA-D8). A signal carries a
//! short identifier only; whoever hears it re-reads the row, so a lost signal is covered by a consumer's poll. `NOTIFY` is sent on the
//! writer's own transaction connection and is delivered on commit only. The coordinator's `signal_bus` module owns the supervision;
//! every statement it runs is here (the store boundary).

use anyhow::Context;
use sqlx::postgres::{PgConnectOptions, PgListener, PgPoolOptions};
use sqlx::{ConnectOptions, PgConnection, PgPool};
use std::str::FromStr;
use std::time::Duration;

/// The largest payload `notify` accepts (Postgres allows 8000; a payload is an identifier, so anything larger is a bug).
pub const MAX_PAYLOAD: usize = 200;

/// The `application_name` of the LISTEN connection.
pub const APPLICATION_NAME: &str = "kubeclaw-signal-bus";

/// Bound on the connect and on the `LISTEN` statements (the same bound as the lock connections).
const BOUND: Duration = Duration::from_secs(5);

/// A bus channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Channel {
    /// Payload: the turn id (a cancel flag was written).
    Cancel,
    /// Payload: the conversation key hash.
    Queue,
    /// Payload: the approval id.
    Approval,
    /// Payload: the channel instance id.
    Outbox,
    /// Payload: the channel instance id.
    Revoke,
    /// Payload: the new registry generation.
    Registry,
    /// Payload: the hash of the cancelled call's key.
    McpCancel,
    /// Payload: the session id (HA-D15).
    Session,
    /// Payload: `<instance uuid>:<sequence>` (the LISTEN round-trip probe; a replica answers only to its own).
    Ping,
}

impl Channel {
    pub const ALL: [Channel; 9] = [
        Channel::Cancel,
        Channel::Queue,
        Channel::Approval,
        Channel::Outbox,
        Channel::Revoke,
        Channel::Registry,
        Channel::McpCancel,
        Channel::Session,
        Channel::Ping,
    ];

    /// The Postgres channel name.
    pub const fn name(self) -> &'static str {
        match self {
            Channel::Cancel => "kc_cancel",
            Channel::Queue => "kc_queue",
            Channel::Approval => "kc_approval",
            Channel::Outbox => "kc_outbox",
            Channel::Revoke => "kc_revoke",
            Channel::Registry => "kc_registry",
            Channel::McpCancel => "kc_mcp_cancel",
            Channel::Session => "kc_session",
            Channel::Ping => "kc_ping",
        }
    }

    pub fn parse(s: &str) -> Option<Channel> {
        Channel::ALL.into_iter().find(|c| c.name() == s)
    }
}

/// `pg_notify` on the writer's own connection (inside its transaction, so delivery is on commit). An oversized payload is an error.
pub async fn notify(conn: &mut PgConnection, c: Channel, payload: &str) -> sqlx::Result<()> {
    if payload.len() > MAX_PAYLOAD {
        return Err(sqlx::Error::Protocol(format!(
            "signal payload of {} bytes exceeds {MAX_PAYLOAD}",
            payload.len()
        )));
    }
    sqlx::query("SELECT pg_notify($1, $2)")
        .bind(c.name())
        .bind(payload)
        .execute(conn)
        .await?;
    Ok(())
}

/// `pg_notify` on a connection taken from `pool`, outside any transaction, with the failure returned (an acquire timeout or a send
/// error). For a caller that must tell "not sent" from "sent and not answered".
pub async fn notify_pool_checked(pool: &PgPool, c: Channel, payload: &str) -> sqlx::Result<()> {
    let mut conn = pool.acquire().await?;
    notify(&mut conn, c, payload).await
}

/// A best-effort `pg_notify` outside any transaction (advisory signals); a failure is logged at DEBUG.
pub async fn notify_pool(pool: &PgPool, c: Channel, payload: &str) {
    if let Err(e) = notify_pool_checked(pool, c, payload).await {
        tracing::debug!(error = %e, channel = c.name(), "signal notify failed");
    }
}

/// What the listener heard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Notification {
        channel: Channel,
        payload: String,
    },
    /// The connection was lost and re-established (and every channel listened to again): signals in between were missed.
    Reconnected,
}

/// Maps a received notification to an event; `None` for a channel that is not one of the bus's.
fn to_event(channel: &str, payload: &str) -> Option<Event> {
    Some(Event::Notification {
        channel: Channel::parse(channel)?,
        payload: payload.to_string(),
    })
}

/// The dedicated single-connection pool behind the listener: application name, keepalives and a 5 s `statement_timeout` (an idle
/// LISTEN session runs no other statement, and sqlx's re-LISTEN after a reconnect has no timeout of its own).
#[doc(hidden)]
pub fn bus_pool(url: &str) -> anyhow::Result<PgPool> {
    let options = PgConnectOptions::from_str(url)
        .context("parsing the database url")?
        .application_name(APPLICATION_NAME)
        .log_statements(tracing::log::LevelFilter::Debug);
    Ok(PgPoolOptions::new()
        .min_connections(0)
        .max_connections(1)
        .acquire_timeout(BOUND)
        .after_connect(|conn, _| {
            Box::pin(async move {
                for (statement, e) in crate::singleton::set_keepalives(conn).await {
                    tracing::warn!(error = %e, statement, "could not set a keepalive on the signal bus session");
                }
                sqlx::query("SET statement_timeout = '5s'")
                    .execute(&mut *conn)
                    .await?;
                Ok(())
            })
        })
        .connect_lazy_with(options))
}

/// The dedicated LISTEN connection: one connection outside any shared pool, every channel, server-side keepalives.
pub struct Listener {
    url: String,
    /// `None` after an error: the next `recv` builds a fresh listener and reports [`Event::Reconnected`]. sqlx's own retry after a
    /// failed eager reconnect would reconnect silently inside a later `try_recv`, and the lost-signals marker would never be seen.
    inner: Option<PgListener>,
}

impl Listener {
    async fn open(url: &str) -> anyhow::Result<PgListener> {
        let pool = bus_pool(url)?;
        let mut inner = tokio::time::timeout(BOUND, PgListener::connect_with(&pool))
            .await
            .context("connecting the signal bus listener timed out")?
            .context("connecting the signal bus listener")?;
        let names: Vec<&str> = Channel::ALL.iter().map(|c| c.name()).collect();
        tokio::time::timeout(BOUND, inner.listen_all(names))
            .await
            .context("LISTEN timed out")?
            .context("LISTEN")?;
        Ok(inner)
    }

    /// Connects and listens to every channel, each step bounded by five seconds.
    pub async fn connect(url: &str) -> anyhow::Result<Listener> {
        Ok(Listener {
            url: url.to_string(),
            inner: Some(Self::open(url).await?),
        })
    }

    /// Drops the connection: the next [`recv`](Self::recv) opens a fresh one, listens again and reports [`Event::Reconnected`]. The
    /// probe's answer to a connection that is up but no longer hears anything.
    pub fn invalidate(&mut self) {
        self.inner = None;
    }

    /// Stops listening on every channel while the connection stays up: the listener then hears nothing and raises no error, which is
    /// what the probe exists to catch. Test only.
    #[doc(hidden)]
    pub async fn unlisten_all(&mut self) -> anyhow::Result<()> {
        if let Some(inner) = self.inner.as_mut() {
            inner.unlisten_all().await.context("UNLISTEN *")?;
        }
        Ok(())
    }

    /// The next event. A lost connection is reported as [`Event::Reconnected`] once it has been re-established and every channel
    /// listened to again: either sqlx did it inside the call, or (after an error) this call rebuilds the connection. An error means
    /// the connection could not be re-established now: a later call retries, and its success is a `Reconnected`. Every step is
    /// bounded (connect and `LISTEN` by five seconds, the rest by the session `statement_timeout`).
    pub async fn recv(&mut self) -> anyhow::Result<Event> {
        let Some(inner) = self.inner.as_mut() else {
            self.inner = Some(Self::open(&self.url).await?);
            return Ok(Event::Reconnected);
        };
        loop {
            match inner.try_recv().await {
                Err(e) => {
                    self.inner = None;
                    return Err(anyhow::Error::new(e).context("signal bus recv"));
                }
                Ok(None) => return Ok(Event::Reconnected),
                Ok(Some(n)) => {
                    if let Some(ev) = to_event(n.channel(), n.payload()) {
                        return Ok(ev);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_foreign_channel_maps_to_no_event_and_a_bus_channel_to_one() {
        assert_eq!(to_event("kc_unrelated", "x"), None);
        assert_eq!(to_event("", "x"), None);
        assert_eq!(
            to_event("kc_queue", "h"),
            Some(Event::Notification {
                channel: Channel::Queue,
                payload: "h".into()
            })
        );
    }
}
