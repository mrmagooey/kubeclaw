//! Which owners of unfinished turn rows are dead (HA-D3, HA-D5), and who may claim a dead owner's row first.
//!
//! An owner is DEAD when it has no live `coordinator_instance` row (never registered, stopped, or its heartbeat is older than the
//! alive window), or when its row still reads alive but its instance lock is free: a process that died less than a heartbeat window ago
//! has a live-looking row, and only the lock (a session lock on a dedicated connection, released by the server when the connection
//! dies) proves it gone. An owner that holds its lock is alive whatever its lease says; a frozen one is caught by its lapsed lease
//! instead (the claim query takes lapsed rows of any owner).
//!
//! The lock is probed on a connection of its own ([`PgLockProbe`]): the leader session's ping mutex must never wait on a probe.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::Context;
use async_trait::async_trait;
use kubeclaw_store::singleton::{instance_lock_name, lock_key_for, lock_takeable};
use kubeclaw_store::turn::foreign_owners;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

/// The bound on the wait for the probe connection and on every statement of a probe.
pub const PROBE_BOUND: Duration = Duration::from_secs(5);
/// The most live-looking owners one pass probes; an owner beyond it waits for the next pass.
pub const MAX_PROBES_PER_PASS: usize = 16;
/// How long a replica without a session on a row's channel instance waits, from first seeing the row, before it claims it.
pub const CLAIM_STAGGER: Duration = Duration::from_secs(2);

/// Whether an owner's instance lock is free.
#[async_trait]
pub trait LockProbe: Send + Sync {
    /// True: the lock is free, so the owner's process is gone. An error says nothing about the owner.
    async fn takeable(&self, owner: Uuid) -> anyhow::Result<bool>;
}

/// The probe that never finds a lock free: an owner with a live row counts as live (tests that register their own peers).
pub struct NoProbe;

#[async_trait]
impl LockProbe for NoProbe {
    async fn takeable(&self, _owner: Uuid) -> anyhow::Result<bool> {
        Ok(false)
    }
}

/// The `application_name` of the probe's connection.
pub const LOCK_PROBE_APPLICATION_NAME: &str = "kubeclaw-lock-probe";

/// Probes through one lazily opened connection of its own.
pub struct PgLockProbe {
    url: String,
    conn: tokio::sync::Mutex<Option<PgConnection>>,
}

impl PgLockProbe {
    pub fn new(database_url: &str) -> Self {
        Self {
            url: database_url.to_string(),
            conn: tokio::sync::Mutex::new(None),
        }
    }

    async fn probe_once(&self, owner: Uuid) -> anyhow::Result<bool> {
        let mut guard = self.conn.lock().await;
        if guard.is_none() {
            *guard = Some(
                crate::singleton::connect_session(&self.url, LOCK_PROBE_APPLICATION_NAME).await?,
            );
        }
        let conn = guard.as_mut().expect("connected above");
        let name = instance_lock_name(owner);
        let result: Result<bool, sqlx::Error> = async {
            let key = lock_key_for(conn, &name).await?;
            lock_takeable(conn, key).await
        }
        .await;
        match result {
            Ok(v) => Ok(v),
            Err(e) => {
                // The connection may be dead (or left mid-statement): drop it so the next attempt opens a fresh one.
                *guard = None;
                Err(e.into())
            }
        }
    }
}

#[async_trait]
impl LockProbe for PgLockProbe {
    async fn takeable(&self, owner: Uuid) -> anyhow::Result<bool> {
        // One reconnect on a dead connection: the first failure drops the connection, the second attempt opens a new one. The mutex wait
        // and the statements sit inside one bound per attempt.
        let mut last = None;
        for _ in 0..2 {
            match tokio::time::timeout(PROBE_BOUND, self.probe_once(owner)).await {
                Ok(Ok(v)) => return Ok(v),
                Ok(Err(e)) => last = Some(e),
                Err(_) => {
                    // A timed-out attempt may hold the connection mid-statement; the next attempt waits on the mutex, which the
                    // dropped future released, and its connection is replaced below.
                    self.conn.lock().await.take();
                    last = Some(anyhow::anyhow!("no answer within {PROBE_BOUND:?}"));
                }
            }
        }
        Err(last.expect("two attempts ran")).context("probing an owner's instance lock")
    }
}

/// The owners already warned about as frozen: the warning is logged once per frozen spell. An owner leaves the set when it has no
/// foreign rows any more or when its row reads alive again (a recovered owner), so it stays bounded and an owner that freezes again
/// later is warned about again.
pub type Warned = Mutex<std::collections::HashSet<Uuid>>;

/// The owners of unfinished rows other than `me` that are dead: every owner whose row is not alive, and the live-looking ones whose lock
/// the probe finds free. An owner whose row is not stopped but whose heartbeat has aged is dead too, and is probed only to warn (once,
/// see [`Warned`]) when its lock is still held (a frozen or stalled process; its rows are claimed now and fenced by `take_over`). At
/// most [`MAX_PROBES_PER_PASS`] owners are probed, the live-looking first so aged owners never use up their budget; one beyond waits for
/// the next pass. A probe error skips that owner for this pass (logged), ends the pass's probing (a per-pass breaker: the unprobed owners are skipped too, never claimed on an error) and never hides the owners that are clearly dead.
pub async fn dead_owners(
    pool: &PgPool,
    probe: &dyn LockProbe,
    warned: &Warned,
    me: Uuid,
) -> anyhow::Result<Vec<Uuid>> {
    let owners = foreign_owners(pool, me)
        .await
        .context("listing the owners of unfinished turns")?;
    warned
        .lock()
        .unwrap()
        .retain(|w| owners.iter().any(|o| o.owner == *w && !o.row_alive));
    let mut dead = Vec::new();
    let mut probed = 0usize;
    // The per-pass breaker: after the first probe error (a failed connect or a timeout) the rest of the pass probes nobody, so a slow
    // database costs one probe's bound instead of one per owner. The owners left unprobed are skipped, never claimed.
    let mut tripped = false;
    for o in &owners {
        if !o.row_alive {
            dead.push(o.owner);
        } else if probed < MAX_PROBES_PER_PASS && !tripped {
            probed += 1;
            match probe.takeable(o.owner).await {
                Ok(true) => dead.push(o.owner),
                Ok(false) => {}
                Err(e) => {
                    tripped = true;
                    tracing::warn!(owner = %o.owner, error = %format!("{e:#}"), "recovery: probing an owner's lock failed; skipping it for this pass")
                }
            }
        }
    }
    for o in owners.iter().filter(|o| !o.row_alive && o.heartbeat_aged) {
        if probed >= MAX_PROBES_PER_PASS || tripped {
            break;
        }
        if warned.lock().unwrap().contains(&o.owner) {
            continue;
        }
        probed += 1;
        match probe.takeable(o.owner).await {
            Ok(false) => {
                warned.lock().unwrap().insert(o.owner);
                tracing::warn!(owner = %o.owner, "recovery: owner heartbeat aged, lock held: frozen or stalled; its rows are claimed now and fenced by take_over");
            }
            Ok(true) => {}
            Err(_) => tripped = true,
        }
    }
    Ok(dead)
}

/// Who claims a dead owner's row first: a replica holding a session of the row's channel instance claims at once (the End and the
/// resumed run reach the user through it); the others wait `stagger` from first seeing the row, so one of the session holders usually wins.
pub struct ClaimPreference {
    stagger: Duration,
    first_seen: Mutex<HashMap<Uuid, Instant>>,
}

impl ClaimPreference {
    pub fn new(stagger: Duration) -> Self {
        Self {
            stagger,
            first_seen: Mutex::new(HashMap::new()),
        }
    }

    /// Whether this replica may claim `turn` now (see the type). `now` is passed in so tests drive the clock.
    pub fn may_claim(&self, turn: Uuid, has_session: bool, now: Instant) -> bool {
        if self.stagger.is_zero() || has_session {
            return true;
        }
        let mut seen = self.first_seen.lock().unwrap_or_else(|e| e.into_inner());
        let first = *seen.entry(turn).or_insert(now);
        now.saturating_duration_since(first) >= self.stagger
    }

    /// Forgets every row not in `seen` (the rows of the last pass), so the memory is bounded by what is waiting.
    pub fn forget_except(&self, seen: &[Uuid]) {
        let keep: std::collections::HashSet<&Uuid> = seen.iter().collect();
        self.first_seen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|id, _| keep.contains(id));
    }

    #[cfg(test)]
    fn tracked(&self) -> usize {
        self.first_seen.lock().unwrap().len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kubeclaw_store::turn::NIL_OWNER;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingProbe {
        calls: AtomicUsize,
        answer: Result<bool, &'static str>,
    }

    #[async_trait]
    impl LockProbe for CountingProbe {
        async fn takeable(&self, _owner: Uuid) -> anyhow::Result<bool> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.answer.map_err(|e| anyhow::anyhow!(e))
        }
    }

    fn probe(answer: Result<bool, &'static str>) -> CountingProbe {
        CountingProbe {
            calls: AtomicUsize::new(0),
            answer,
        }
    }

    async fn pool() -> (PgPool, kubeclaw_test_support::Guard) {
        kubeclaw_test_support::fresh_db().await
    }

    async fn seed_turn(pool: &PgPool, owner: Uuid) {
        use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
        let have: i64 = sqlx::query_scalar("SELECT count(*) FROM channel_instance WHERE id = 'c'")
            .fetch_one(pool)
            .await
            .unwrap();
        if have == 0 {
            insert_channel(pool, "c", "none").await;
        }
        let user = insert_user(pool, &format!("u-{}", Uuid::new_v4()), None, "active").await;
        sqlx::query(
            "INSERT INTO turn (id, kind, state, owner_instance, lease_until, channel_instance_id, conversation_ref, principal_id) \
             VALUES ($1, 'inbound', 'running', $2, now() + interval '60 seconds', 'c', $4, $3)",
        )
        .bind(Uuid::new_v4())
        .bind(owner)
        .bind(user)
        // One running row per conversation key (migration 0114).
        .bind(Uuid::new_v4().to_string())
        .execute(pool)
        .await
        .unwrap();
    }

    async fn register_alive(pool: &PgPool, id: Uuid) {
        sqlx::query(
            "INSERT INTO coordinator_instance (id, pod_name, pod_ip, gateway_port, admin_port, grpc_port, tls, binary_version, schema_version, mode) \
             VALUES ($1, 'p', '10.0.0.1', 1, 2, 3, false, '0.1.0', 1, 'single')",
        )
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_dead_row_needs_no_probe_and_a_live_row_is_probed_once() {
        let (pool, _g) = pool().await;
        let (me, dead, live) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        seed_turn(&pool, dead).await;
        seed_turn(&pool, live).await;
        seed_turn(&pool, live).await;
        register_alive(&pool, live).await;
        let p = probe(Ok(false));
        let got = dead_owners(&pool, &p, &Warned::default(), me)
            .await
            .unwrap();
        assert_eq!(got, vec![dead]);
        assert_eq!(
            p.calls.load(Ordering::SeqCst),
            1,
            "only the live-looking owner, once"
        );
    }

    #[tokio::test]
    async fn a_takeable_lock_makes_a_live_row_dead() {
        let (pool, _g) = pool().await;
        let (me, live) = (Uuid::new_v4(), Uuid::new_v4());
        seed_turn(&pool, live).await;
        register_alive(&pool, live).await;
        assert_eq!(
            dead_owners(&pool, &probe(Ok(true)), &Warned::default(), me)
                .await
                .unwrap(),
            vec![live]
        );
    }

    #[tokio::test]
    async fn a_probe_error_skips_that_owner_but_the_clearly_dead_are_still_returned() {
        let (pool, _g) = pool().await;
        let (me, live, rowless, stopped) = (
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
        );
        for o in [live, rowless, stopped] {
            seed_turn(&pool, o).await;
        }
        seed_turn(&pool, NIL_OWNER).await;
        register_alive(&pool, live).await;
        register_alive(&pool, stopped).await;
        kubeclaw_store::coordinator_instance::mark_stopped(&pool, stopped)
            .await
            .unwrap();
        let p = probe(Err("boom"));
        let mut got = dead_owners(&pool, &p, &Warned::default(), me)
            .await
            .unwrap();
        got.sort();
        let mut want = vec![rowless, stopped, NIL_OWNER];
        want.sort();
        assert_eq!(got, want, "the live-looking owner is skipped, not guessed");
        assert_eq!(p.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn the_first_probe_error_stops_the_probes_of_the_pass() {
        let (pool, _g) = pool().await;
        let (me, rowless) = (Uuid::new_v4(), Uuid::new_v4());
        seed_turn(&pool, rowless).await;
        let live: Vec<Uuid> = (0..3).map(|_| Uuid::new_v4()).collect();
        for o in &live {
            seed_turn(&pool, *o).await;
            register_alive(&pool, *o).await;
        }
        let aged = Uuid::new_v4();
        seed_turn(&pool, aged).await;
        register_alive(&pool, aged).await;
        sqlx::query("UPDATE coordinator_instance SET last_seen_at = now() - interval '30 seconds' WHERE id = $1")
            .bind(aged)
            .execute(&pool)
            .await
            .unwrap();
        let p = probe(Err("connect refused"));
        let got = dead_owners(&pool, &p, &Warned::default(), me)
            .await
            .unwrap();
        assert!(got.contains(&rowless) && got.contains(&aged), "{got:?}");
        assert!(
            live.iter().all(|o| !got.contains(o)),
            "a probe error never claims: {got:?}"
        );
        assert_eq!(
            p.calls.load(Ordering::SeqCst),
            1,
            "one failed probe ends the pass's probing"
        );
    }

    #[tokio::test]
    async fn an_aged_heartbeat_is_dead_and_its_lock_is_probed_and_a_held_lock_is_warned_about() {
        let (pool, _g) = pool().await;
        let (me, aged) = (Uuid::new_v4(), Uuid::new_v4());
        seed_turn(&pool, aged).await;
        register_alive(&pool, aged).await;
        sqlx::query("UPDATE coordinator_instance SET last_seen_at = now() - interval '30 seconds' WHERE id = $1")
            .bind(aged)
            .execute(&pool)
            .await
            .unwrap();
        let buf = LogBuf::default();
        let sub = tracing_subscriber::fmt()
            .with_writer(buf.clone())
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .finish();
        let _g2 = tracing::subscriber::set_default(sub);
        let held = probe(Ok(false));
        assert_eq!(
            dead_owners(&pool, &held, &Warned::default(), me)
                .await
                .unwrap(),
            vec![aged]
        );
        assert_eq!(
            held.calls.load(Ordering::SeqCst),
            1,
            "an aged owner is probed"
        );
        assert!(buf.text().contains("fenced by take_over"), "{}", buf.text());
        let free = LogBuf::default();
        let sub = tracing_subscriber::fmt()
            .with_writer(free.clone())
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .finish();
        let _g3 = tracing::subscriber::set_default(sub);
        assert_eq!(
            dead_owners(&pool, &probe(Ok(true)), &Warned::default(), me)
                .await
                .unwrap(),
            vec![aged]
        );
        assert!(
            !free.text().contains("frozen or stalled"),
            "{}",
            free.text()
        );
    }

    #[derive(Clone, Default)]
    struct LogBuf(std::sync::Arc<Mutex<Vec<u8>>>);

    impl LogBuf {
        fn text(&self) -> String {
            String::from_utf8_lossy(&self.0.lock().unwrap()).to_string()
        }
    }

    impl std::io::Write for LogBuf {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogBuf {
        type Writer = LogBuf;
        fn make_writer(&'a self) -> LogBuf {
            self.clone()
        }
    }

    async fn aged_owner(pool: &PgPool) -> Uuid {
        let o = Uuid::new_v4();
        seed_turn(pool, o).await;
        register_alive(pool, o).await;
        sqlx::query("UPDATE coordinator_instance SET last_seen_at = now() - interval '30 seconds' WHERE id = $1")
            .bind(o)
            .execute(pool)
            .await
            .unwrap();
        o
    }

    #[tokio::test]
    async fn a_frozen_owner_is_warned_about_once_and_the_memory_is_pruned_to_the_owners_still_foreign(
    ) {
        let (pool, _g) = pool().await;
        let me = Uuid::new_v4();
        let aged = aged_owner(&pool).await;
        let buf = LogBuf::default();
        let sub = tracing_subscriber::fmt()
            .with_writer(buf.clone())
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .finish();
        let _g2 = tracing::subscriber::set_default(sub);
        let (held, warned) = (probe(Ok(false)), Warned::default());
        for _ in 0..3 {
            dead_owners(&pool, &held, &warned, me).await.unwrap();
        }
        assert_eq!(
            buf.text().matches("frozen or stalled").count(),
            1,
            "{}",
            buf.text()
        );
        assert_eq!(
            held.calls.load(Ordering::SeqCst),
            1,
            "a warned owner is not probed again"
        );
        assert!(warned.lock().unwrap().contains(&aged));
        sqlx::query("DELETE FROM turn WHERE owner_instance = $1")
            .bind(aged)
            .execute(&pool)
            .await
            .unwrap();
        dead_owners(&pool, &held, &warned, me).await.unwrap();
        assert!(
            warned.lock().unwrap().is_empty(),
            "an owner with no rows is forgotten"
        );
    }

    #[tokio::test]
    async fn an_owner_that_recovers_and_freezes_again_is_warned_about_again() {
        let (pool, _g) = pool().await;
        let me = Uuid::new_v4();
        let aged = aged_owner(&pool).await;
        let buf = LogBuf::default();
        let sub = tracing_subscriber::fmt()
            .with_writer(buf.clone())
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .finish();
        let _g2 = tracing::subscriber::set_default(sub);
        let (held, warned) = (probe(Ok(false)), Warned::default());
        dead_owners(&pool, &held, &warned, me).await.unwrap();
        assert_eq!(buf.text().matches("frozen or stalled").count(), 1);
        for age in ["0 seconds", "30 seconds"] {
            sqlx::query(&format!(
                "UPDATE coordinator_instance SET last_seen_at = now() - interval '{age}' WHERE id = $1"
            ))
            .bind(aged)
            .execute(&pool)
            .await
            .unwrap();
            dead_owners(&pool, &held, &warned, me).await.unwrap();
        }
        assert_eq!(
            buf.text().matches("frozen or stalled").count(),
            2,
            "{}",
            buf.text()
        );
    }

    #[tokio::test]
    async fn aged_owners_never_use_up_the_probe_budget_of_the_live_looking_ones() {
        let (pool, _g) = pool().await;
        let me = Uuid::new_v4();
        for _ in 0..MAX_PROBES_PER_PASS {
            aged_owner(&pool).await;
        }
        let mut live = Vec::new();
        for _ in 0..3 {
            let o = Uuid::new_v4();
            seed_turn(&pool, o).await;
            register_alive(&pool, o).await;
            live.push(o);
        }
        let got = dead_owners(&pool, &probe(Ok(true)), &Warned::default(), me)
            .await
            .unwrap();
        for o in live {
            assert!(
                got.contains(&o),
                "a live-looking owner whose lock is free is found dead"
            );
        }
    }

    #[tokio::test]
    async fn at_most_sixteen_owners_are_probed_per_pass() {
        let (pool, _g) = pool().await;
        let me = Uuid::new_v4();
        for _ in 0..(MAX_PROBES_PER_PASS + 4) {
            let o = Uuid::new_v4();
            seed_turn(&pool, o).await;
            register_alive(&pool, o).await;
        }
        let p = probe(Ok(true));
        let got = dead_owners(&pool, &p, &Warned::default(), me)
            .await
            .unwrap();
        assert_eq!(p.calls.load(Ordering::SeqCst), MAX_PROBES_PER_PASS);
        assert_eq!(
            got.len(),
            MAX_PROBES_PER_PASS,
            "the owners beyond the cap wait for the next pass"
        );
    }

    #[test]
    fn the_preference_lets_a_session_holder_claim_at_once_and_others_after_the_stagger() {
        let pref = ClaimPreference::new(CLAIM_STAGGER);
        let t0 = Instant::now();
        let row = Uuid::new_v4();
        assert!(
            pref.may_claim(row, true, t0),
            "a session holder claims at once"
        );
        assert!(
            !pref.may_claim(row, false, t0),
            "first sighting starts the wait"
        );
        assert!(!pref.may_claim(row, false, t0 + Duration::from_millis(1900)));
        assert!(pref.may_claim(row, false, t0 + CLAIM_STAGGER));
        let zero = ClaimPreference::new(Duration::ZERO);
        assert!(
            zero.may_claim(row, false, t0),
            "no stagger: everyone claims"
        );
    }

    #[test]
    fn forget_except_bounds_the_memory() {
        let pref = ClaimPreference::new(CLAIM_STAGGER);
        let t0 = Instant::now();
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        pref.may_claim(a, false, t0);
        pref.may_claim(b, false, t0);
        assert_eq!(pref.tracked(), 2);
        pref.forget_except(&[b]);
        assert_eq!(pref.tracked(), 1);
        pref.forget_except(&[]);
        assert_eq!(pref.tracked(), 0);
    }
}
