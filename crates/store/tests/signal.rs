//! The signal channels and the dedicated listener (HA-D8): names, delivery on commit only, reconnect, foreign channels skipped.

use kubeclaw_store::signal::{notify, Channel, Event, Listener, APPLICATION_NAME, MAX_PAYLOAD};
use sqlx::{Connection, PgConnection, PgPool};
use std::time::{Duration, Instant};

async fn next(l: &mut Listener, within: Duration) -> Option<Event> {
    tokio::time::timeout(within, l.recv())
        .await
        .ok()
        .map(|r| r.unwrap())
}

/// Receives events until `want` matches or the deadline passes.
async fn until(l: &mut Listener, mut want: impl FnMut(&Event) -> bool) -> Event {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let ev = next(l, left).await.expect("deadline: no matching event");
        if want(&ev) {
            return ev;
        }
    }
}

#[test]
fn channel_names_round_trip_and_cover_every_spec_channel() {
    let names: Vec<&str> = Channel::ALL.iter().map(|c| c.name()).collect();
    assert_eq!(
        names,
        [
            "kc_cancel",
            "kc_queue",
            "kc_approval",
            "kc_outbox",
            "kc_revoke",
            "kc_registry",
            "kc_mcp_cancel",
            "kc_session",
            "kc_ping"
        ]
    );
    for c in Channel::ALL {
        assert_eq!(Channel::parse(c.name()), Some(c));
    }
    assert_eq!(Channel::parse("kc_nope"), None);
    assert_eq!(Channel::parse(""), None);
}

#[tokio::test]
async fn a_notify_is_delivered_to_a_listener_only_on_commit() {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let mut l = Listener::connect(g.url()).await.unwrap();
    let mut tx = pool.begin().await.unwrap();
    notify(&mut tx, Channel::Queue, "abc").await.unwrap();
    assert!(next(&mut l, Duration::from_millis(300)).await.is_none());
    tx.commit().await.unwrap();
    let ev = until(&mut l, |e| matches!(e, Event::Notification { .. })).await;
    assert_eq!(
        ev,
        Event::Notification {
            channel: Channel::Queue,
            payload: "abc".into()
        }
    );
}

#[tokio::test]
async fn a_rolled_back_notify_is_never_delivered() {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let mut l = Listener::connect(g.url()).await.unwrap();
    let mut tx = pool.begin().await.unwrap();
    notify(&mut tx, Channel::Cancel, "gone").await.unwrap();
    tx.rollback().await.unwrap();
    let mut tx = pool.begin().await.unwrap();
    notify(&mut tx, Channel::Cancel, "kept").await.unwrap();
    tx.commit().await.unwrap();
    let ev = until(&mut l, |e| matches!(e, Event::Notification { .. })).await;
    assert_eq!(
        ev,
        Event::Notification {
            channel: Channel::Cancel,
            payload: "kept".into()
        }
    );
}

#[tokio::test]
async fn an_oversized_payload_is_refused_by_notify() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let mut conn = pool.acquire().await.unwrap();
    let big = "x".repeat(MAX_PAYLOAD + 1);
    assert!(notify(&mut conn, Channel::Outbox, &big).await.is_err());
    let ok = "x".repeat(MAX_PAYLOAD);
    notify(&mut conn, Channel::Outbox, &ok).await.unwrap();
}

async fn listener_backends(pool: &PgPool) -> Vec<i32> {
    sqlx::query_scalar("SELECT pid FROM pg_stat_activity WHERE application_name = $1 AND datname = current_database()")
        .bind(APPLICATION_NAME)
        .fetch_all(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_killed_listener_backend_yields_reconnected_then_delivers_again() {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let mut l = Listener::connect(g.url()).await.unwrap();
    let pids = listener_backends(&pool).await;
    assert_eq!(pids.len(), 1, "one dedicated backend: {pids:?}");
    sqlx::query("SELECT pg_terminate_backend($1)")
        .bind(pids[0])
        .execute(&pool)
        .await
        .unwrap();
    let ev = until(&mut l, |e| matches!(e, Event::Reconnected)).await;
    assert_eq!(ev, Event::Reconnected);
    let mut conn = PgConnection::connect(g.url()).await.unwrap();
    notify(&mut conn, Channel::Revoke, "ch1").await.unwrap();
    let ev = until(&mut l, |e| matches!(e, Event::Notification { .. })).await;
    assert_eq!(
        ev,
        Event::Notification {
            channel: Channel::Revoke,
            payload: "ch1".into()
        }
    );
}

#[tokio::test]
async fn an_unlistened_channel_is_not_delivered() {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let mut l = Listener::connect(g.url()).await.unwrap();
    // Not LISTENed by the bus, so nothing arrives; a known channel after it is the next event (the skip of a foreign channel name
    // is unit-tested on the pure mapping in src/signal.rs).
    sqlx::query("SELECT pg_notify('kc_unrelated', 'x')")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("SELECT pg_notify('kc_session', 's1')")
        .execute(&pool)
        .await
        .unwrap();
    let ev = next(&mut l, Duration::from_secs(20)).await.unwrap();
    assert_eq!(
        ev,
        Event::Notification {
            channel: Channel::Session,
            payload: "s1".into()
        }
    );
}

#[tokio::test]
async fn the_listener_session_carries_a_five_second_statement_timeout() {
    // A stalled re-LISTEN cannot be provoked portably (LISTEN takes no blocking lock), so this pins the setting that bounds it: the
    // pool every listener (and every reconnect) draws its connection from sets it in `after_connect`.
    let (_pool, g) = kubeclaw_test_support::fresh_db().await;
    let bus = kubeclaw_store::signal::bus_pool(g.url()).unwrap();
    let t: String = sqlx::query_scalar("SHOW statement_timeout")
        .fetch_one(&bus)
        .await
        .unwrap();
    assert_eq!(t, "5s");
    let name: String = sqlx::query_scalar("SHOW application_name")
        .fetch_one(&bus)
        .await
        .unwrap();
    assert_eq!(name, APPLICATION_NAME);
}
