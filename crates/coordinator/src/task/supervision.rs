//! Who supervises a background Job row (HA-D7). Every row carries `task.supervisor_instance`. A pass sorts its rows into three groups:
//! this replica's own rows (handled by every replica), rows of a live peer (skipped), and rows whose supervisor is dead or absent
//! (adopted by the leader alone, by compare-and-set on the supervisor value it saw).

use std::collections::HashSet;

use kubeclaw_store::task::{self, TaskId};
use uuid::Uuid;

use crate::turn::dead_owner::{LockProbe, MAX_PROBES_PER_PASS};
use crate::turn::TurnDeps;

/// What a pass does with one row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stake {
    /// Named this process: handled as before.
    Ours,
    /// Dead or absent supervisor (the value seen): the leader may take it.
    Adopt(Option<Uuid>),
    /// A live peer's: left alone.
    Peer,
}

pub(crate) fn stake(supervisor: Option<Uuid>, me: Uuid, dead: &HashSet<Uuid>) -> Stake {
    match supervisor {
        Some(s) if s == me => Stake::Ours,
        Some(s) if !dead.contains(&s) => Stake::Peer,
        seen => Stake::Adopt(seen),
    }
}

/// The supervisors of Job rows other than `me` that are dead: every supervisor without a live instance row (no probe needed) first,
/// then the live-looking ones whose lock is free (a process that died less than a heartbeat window ago). At most
/// [`MAX_PROBES_PER_PASS`] are probed. The first probe error trips a per-call breaker (as in `dead_owners`): probing stops, the
/// partial set is kept, one warning is logged, and the unprobed supervisors are skipped, never adopted on an error. Only listing the
/// supervisors can fail.
pub async fn dead_supervisors(
    pool: &sqlx::PgPool,
    probe: &dyn LockProbe,
    me: Uuid,
) -> anyhow::Result<HashSet<Uuid>> {
    let owners = task::foreign_supervisors(pool, me).await?;
    let mut dead: HashSet<Uuid> = owners
        .iter()
        .filter(|o| !o.row_alive)
        .map(|o| o.owner)
        .collect();
    for o in owners
        .iter()
        .filter(|o| o.row_alive)
        .take(MAX_PROBES_PER_PASS)
    {
        match probe.takeable(o.owner).await {
            Ok(true) => {
                dead.insert(o.owner);
            }
            Ok(false) => {}
            Err(e) => {
                tracing::warn!(supervisor = %o.owner, error = %format!("{e:#}"), "job supervision: probing a supervisor's lock failed; the unprobed supervisors are skipped this pass");
                break;
            }
        }
    }
    Ok(dead)
}

/// Which of a pass's rows this replica may handle. `dead` is computed once, on the first row that names a foreign supervisor.
pub(crate) struct Admission<'a> {
    deps: &'a TurnDeps,
    dead: Option<HashSet<Uuid>>,
}

impl<'a> Admission<'a> {
    pub(crate) fn new(deps: &'a TurnDeps) -> Self {
        Self { deps, dead: None }
    }

    async fn dead_set(&mut self, me: Uuid) -> &HashSet<Uuid> {
        if self.dead.is_none() {
            let s = self.deps.background.singletons();
            // Only the leader adopts, so a non-leader has no use for the dead set and runs no lock probes.
            let set = if !s.gate().is_leader() {
                HashSet::new()
            } else {
                match dead_supervisors(&self.deps.pool, s.probe().as_ref(), me).await {
                    Ok(set) => set,
                    Err(e) => {
                        tracing::warn!(error = %format!("{e:#}"), "job supervision: finding dead supervisors failed; foreign rows are left alone this pass");
                        HashSet::new()
                    }
                }
            };
            self.dead = Some(set);
        }
        self.dead.as_ref().expect("set above")
    }

    /// The running Job rows this pass may act on, oldest first: a live peer's rows are filtered out in the query (see
    /// `task::running_job_rows_supervised`), so they cannot fill the batch. The live-looking supervisors found dead are probed once and
    /// the answer is reused by [`admit`](Self::admit).
    pub(crate) async fn running_rows(
        &mut self,
        limit: i64,
    ) -> anyhow::Result<Vec<task::SupervisedJob>> {
        let (me, dead) = self.me_and_dead().await;
        let adoptable = self.deps.background.singletons().gate().is_leader();
        task::running_job_rows_supervised(&self.deps.pool, me, &dead, adoptable, limit).await
    }

    /// The terminal, unreaped Job rows this pass may act on (see [`running_rows`](Self::running_rows)).
    pub(crate) async fn unreaped_rows(
        &mut self,
        limit: i64,
    ) -> anyhow::Result<Vec<task::SupervisedJob>> {
        let (me, dead) = self.me_and_dead().await;
        let adoptable = self.deps.background.singletons().gate().is_leader();
        task::unreaped_job_rows_supervised(&self.deps.pool, me, &dead, adoptable, limit).await
    }

    async fn me_and_dead(&mut self) -> (Uuid, Vec<Uuid>) {
        let me = self.deps.background.instance_id();
        let dead = self.dead_set(me).await.iter().copied().collect();
        (me, dead)
    }

    /// `true` when the row is to be handled now. An adoption re-verifies leadership immediately before it; with `claim` the supervisor
    /// is also taken by compare-and-set (reconcile), without it the caller's own idempotent step is the claim (reap).
    pub(crate) async fn admit(
        &mut self,
        id: TaskId,
        supervisor: Option<Uuid>,
        claim: bool,
    ) -> bool {
        let me = self.deps.background.instance_id();
        if supervisor == Some(me) {
            return true;
        }
        let kind = if supervisor.is_some() {
            let dead = self.dead_set(me).await.clone();
            stake(supervisor, me, &dead)
        } else {
            stake(None, me, &HashSet::new())
        };
        match kind {
            Stake::Ours => true,
            Stake::Peer => {
                tracing::debug!(task = %id.0, "job supervision: a live peer supervises this Job; skipped");
                false
            }
            Stake::Adopt(seen) => {
                let gate = self.deps.background.singletons().gate();
                if !gate.is_leader() || !gate.verify().await {
                    tracing::debug!(task = %id.0, "job supervision: not the leader; an unsupervised Job waits for it");
                    return false;
                }
                if !claim {
                    return true;
                }
                match task::claim_job_supervision(&self.deps.pool, id, seen, me).await {
                    Ok(true) => true,
                    Ok(false) => {
                        tracing::debug!(task = %id.0, "job supervision: another replica claimed this Job first");
                        false
                    }
                    Err(e) => {
                        tracing::warn!(task = %id.0, error = ?e, "job supervision: claiming a Job failed; retried next tick");
                        false
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn stake_classifies_ours_adoptable_and_peer() {
        let me = Uuid::new_v4();
        let peer = Uuid::new_v4();
        let gone = Uuid::new_v4();
        let dead: HashSet<Uuid> = [gone].into();
        assert_eq!(stake(Some(me), me, &dead), Stake::Ours);
        assert_eq!(stake(None, me, &dead), Stake::Adopt(None));
        assert_eq!(stake(Some(gone), me, &dead), Stake::Adopt(Some(gone)));
        assert_eq!(stake(Some(peer), me, &dead), Stake::Peer);
    }

    struct CountingProbe {
        calls: AtomicUsize,
        answer: Result<bool, &'static str>,
    }

    #[async_trait::async_trait]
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

    async fn seed_job(pool: &sqlx::PgPool, supervisor: Uuid) {
        use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
        let have: i64 = sqlx::query_scalar("SELECT count(*) FROM channel_instance WHERE id = 'c'")
            .fetch_one(pool)
            .await
            .unwrap();
        if have == 0 {
            insert_channel(pool, "c", "none").await;
        }
        let user = insert_user(pool, &format!("u-{}", Uuid::new_v4()), None, "active").await;
        let conv: Uuid = sqlx::query_scalar(
            "INSERT INTO conversation (channel_instance_id, conversation_ref) VALUES ('c', 'r-' || gen_random_uuid()::text) RETURNING id",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO task (id, source, capability, external_id, external_key, principal, channel_instance_id, conversation_ref, \
                 conversation_id, origin_turn_id, description, deadline_at, status, supervisor_instance) \
             SELECT $1, 'job', 'slow', 'job:' || $1::text, 'job:' || $1::text, $2, 'c', 'r', $4, 't', 'd', \
                 now() + interval '1 hour', 'running', $3",
        )
        .bind(id)
        .bind(user)
        .bind(supervisor)
        .bind(conv)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn register_alive(pool: &sqlx::PgPool, id: Uuid) {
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
        let (pool, _g) = kubeclaw_test_support::fresh_db().await;
        let (me, dead, live) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        seed_job(&pool, dead).await;
        seed_job(&pool, live).await;
        seed_job(&pool, live).await;
        register_alive(&pool, live).await;
        let p = probe(Ok(false));
        let got = dead_supervisors(&pool, &p, me).await.unwrap();
        assert_eq!(got, HashSet::from([dead]));
        assert_eq!(
            p.calls.load(Ordering::SeqCst),
            1,
            "only the live-looking supervisor, once"
        );
        let takeable = probe(Ok(true));
        let got = dead_supervisors(&pool, &takeable, me).await.unwrap();
        assert_eq!(got, HashSet::from([dead, live]));
    }

    #[tokio::test]
    async fn a_probe_error_keeps_the_clearly_dead_and_stops_probing() {
        let (pool, _g) = kubeclaw_test_support::fresh_db().await;
        let (me, rowless, stopped) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        seed_job(&pool, rowless).await;
        seed_job(&pool, stopped).await;
        register_alive(&pool, stopped).await;
        kubeclaw_store::coordinator_instance::mark_stopped(&pool, stopped)
            .await
            .unwrap();
        let live: Vec<Uuid> = (0..3).map(|_| Uuid::new_v4()).collect();
        for o in &live {
            seed_job(&pool, *o).await;
            register_alive(&pool, *o).await;
        }
        let p = probe(Err("boom"));
        let got = dead_supervisors(&pool, &p, me).await.unwrap();
        assert_eq!(got, HashSet::from([rowless, stopped]));
        assert_eq!(
            p.calls.load(Ordering::SeqCst),
            1,
            "one failed probe ends the probing"
        );
    }
}
