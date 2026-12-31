//! The task-scoped half of the warm dispatch (docs/specs/2026-12-23-v2-task-workspaces.md): which task a call's pod belongs to, how long
//! a busy pod is waited for, and what the model reads when a start is refused. `warm.rs` keeps the claim, start and exec steps.

use std::time::{Duration, Instant};

use kubeclaw_store::warm_sandbox::{self as store, StartError, WarmRow};
use uuid::Uuid;

use super::failure::FailureCode;
use super::sandbox::{self, SandboxEntry};
use super::warm::{BUSY, CONVERSATION_GONE, TASK_ENDED, TOO_MANY};
use super::{TurnContext, TurnDeps};

/// How long a busy conversation pod is waited for, at most.
const CONVERSATION_WAIT_MAX: Duration = Duration::from_secs(30);
/// How long a busy task pod is waited for, at most: sibling runs of one task queue behind each other's calls.
const TASK_WAIT_MAX: Duration = Duration::from_secs(600);
const BUSY_POLL: Duration = Duration::from_millis(250);

/// The busy-wait budget of a call: a task pod waits up to ten minutes, a conversation pod up to 30 s, neither beyond the call's own timeout.
pub(super) fn busy_wait_budget(task_scoped: bool, call_timeout: Duration) -> Duration {
    let max = if task_scoped {
        TASK_WAIT_MAX
    } else {
        CONVERSATION_WAIT_MAX
    };
    max.min(call_timeout)
}

/// The deadline of a waiter while the holder moves files out of the pod (`moving_left` is the time to the holder's `moving_until`):
/// it keeps waiting past its own deadline for as long as the move may last, and then for its usual `budget` again. A waiter never waits
/// on a move longer than the move's own limit.
pub(super) fn move_wait_deadline(
    deadline: Instant,
    now: Instant,
    moving_left: Option<Duration>,
    budget: Duration,
) -> Instant {
    match moving_left {
        Some(left) => deadline.max(now + left + budget),
        None => deadline,
    }
}

/// The time left to a holder's `moving_until`, `None` when it is unset or past.
fn moving_left(row: &WarmRow) -> Option<Duration> {
    let until = row.moving_until?;
    (until - chrono::Utc::now()).to_std().ok()
}

/// One poll interval of a task pod's wait: 250 ms plus or minus 25 %, so waiting siblings do not poll in step. `unit` is in `0.0..=1.0`.
pub(super) fn jittered_poll(unit: f64) -> Duration {
    BUSY_POLL.mul_f64(0.75 + 0.5 * unit.clamp(0.0, 1.0))
}

/// The task a call's pod belongs to: `None` for a conversation sandbox, the run's scope task for a task sandbox. A task sandbox outside a
/// background run with a conversation is refused here too (the dispatcher already checked: defence in depth).
pub(super) fn scope_task(
    entry: &SandboxEntry,
    ctx: &TurnContext,
) -> Result<Option<Uuid>, &'static str> {
    if !entry.task_scoped() {
        return Ok(None);
    }
    match sandbox::task_refusal(ctx) {
        Some(text) => Err(text),
        None => Ok(ctx.scope_task()),
    }
}

/// The lifetime of a new pod: the manifest's `max_seconds` under the ceiling of its kind.
pub(super) fn lifetime(
    warm: sandbox::Warm,
    settings: super::control::SandboxWarm,
    task: bool,
) -> Duration {
    let ceiling = if task {
        settings.task_max_seconds
    } else {
        settings.max_seconds
    };
    Duration::from_secs(warm.max_seconds.min(ceiling))
}

/// What a refused start says: `(outcome label, failure code, the whole model-visible text)`. `Exists` (a concurrent start won) is no
/// refusal: the caller claims again. `class_of` names the class of a volume that was busy.
pub(super) fn start_error_refusal(
    e: &StartError,
    class_of: &dyn Fn(Uuid) -> String,
) -> Option<(&'static str, FailureCode, String)> {
    let unavailable = FailureCode::ToolUnavailable;
    Some(match e {
        StartError::Exists => return None,
        StartError::CapExceeded(_) => ("refused", FailureCode::QuotaExceeded, TOO_MANY.into()),
        StartError::Gone => ("refused", unavailable, CONVERSATION_GONE.into()),
        StartError::TaskEnded => ("refused", unavailable, TASK_ENDED.into()),
        StartError::Busy => ("busy", unavailable, BUSY.into()),
        StartError::VolumeBusy(id) => (
            "busy",
            unavailable,
            format!("the volume '{}' is busy; try again", class_of(*id)),
        ),
        StartError::Db(_) => (
            "refused",
            unavailable,
            crate::task::background_text::TOOL_COULD_NOT_BE_RUN.into(),
        ),
    })
}

/// Counts one wait (and how long it lasted) when it ends, however it ends: a dropped call is counted too.
struct WaitTimer {
    scope: &'static str,
    started: Instant,
}

impl Drop for WaitTimer {
    fn drop(&mut self) {
        sandbox::record_warm_wait(self.scope, self.started.elapsed());
    }
}

/// How often a failing poll is logged: the first failure, then at most one per this interval.
const POLL_WARN_EVERY: Duration = Duration::from_secs(30);

/// Polls the row with non-locking reads until it is no longer `starting`/`busy` (`false`: claim again) or `deadline` passes (`true`).
/// A task pod polls with jitter; a dropped call stops polling at its next await. A wait is counted (and timed) only when the first poll
/// found the row still busy: a row that freed between the claim and the poll never waited. While the holder moves files out
/// (`moving_until`), the deadline moves with [`move_wait_deadline`] (`budget` is the waiter's own busy-wait budget).
pub(super) async fn wait_busy(
    pool: &sqlx::PgPool,
    id: Uuid,
    deadline: &mut Instant,
    budget: Duration,
    task_scoped: bool,
) -> bool {
    let scope = if task_scoped { "task" } else { "conversation" };
    let mut _timer = None;
    let mut last_warn: Option<Instant> = None;
    loop {
        match store::get(pool, id).await {
            Ok(Some(r)) if r.state == "starting" || r.state == "busy" => {
                _timer.get_or_insert_with(|| WaitTimer {
                    scope,
                    started: Instant::now(),
                });
                *deadline = move_wait_deadline(*deadline, Instant::now(), moving_left(&r), budget);
            }
            Ok(_) => return false,
            Err(e) => {
                if last_warn.is_none_or(|t| t.elapsed() >= POLL_WARN_EVERY) {
                    last_warn = Some(Instant::now());
                    tracing::warn!(warm = %id, error = ?e, "polling a busy warm sandbox failed");
                }
            }
        }
        let now = Instant::now();
        if now >= *deadline {
            return true;
        }
        let poll = if task_scoped {
            jittered_poll(rand::random::<f64>())
        } else {
            BUSY_POLL
        };
        tokio::time::sleep(poll.min(*deadline - now)).await;
    }
}

/// Whether the row a `first_use` call runs in is the row admission looked at and still lists the command. When it does, the skipped
/// gate is audited (once the pre-approval is verified against the row); when it does not, the row is released and the call is refused.
pub(super) async fn preapproval_holds(
    deps: &TurnDeps,
    ctx: &TurnContext,
    entry: &SandboxEntry,
    row: &WarmRow,
    pre: Uuid,
    argv0: &str,
    me: Uuid,
) -> bool {
    if row.id != pre || !row.approved_commands.iter().any(|c| c == argv0) {
        let _ = store::release(&deps.pool, row.id, me, None).await;
        return false;
    }
    let via = super::approval::Surface::Channel.via(&ctx.channel_instance);
    if let Err(e) = kubeclaw_store::audit::insert_sandbox_first_use_preapproved(
        &deps.pool,
        ctx.principal.0,
        &entry.name,
        Some(&ctx.turn_id.0),
        &via,
        ctx.agent_run(),
    )
    .await
    {
        tracing::warn!(turn_id = %ctx.turn_id.0, error = ?e, "writing the first_use pre-approval audit row failed");
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turn::failure::FailureCode;
    use kubeclaw_store::warm_sandbox::{CapKind, StartError};
    use std::time::Duration;
    use uuid::Uuid;

    fn s(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    fn ctx(kind: crate::turn::TurnKind, conversation: Uuid) -> crate::turn::TurnContext {
        crate::turn::TurnContext {
            started_via: None,
            kind,
            native_identity: None,
            native_message_id: None,
            origin: Default::default(),
            conversation: crate::ids::ConversationId(conversation),
            principal: kubeclaw_store::PrincipalId(Uuid::new_v4()),
            channel_instance: "chan".into(),
            conversation_ref: "c1".into(),
            turn_id: crate::TurnId("t".into()),
        }
    }

    fn entry(warm: serde_json::Value) -> SandboxEntry {
        let manifest = kubeclaw_store::sandbox::SandboxManifest {
            name: "box".into(),
            image: format!("registry.example/box@sha256:{}", "0".repeat(64)),
            description: "a sandbox".into(),
            commands: serde_json::json!({"mode": "any"}),
            network: "none".into(),
            credentials: vec![],
            runtime_class: None,
            limits: serde_json::json!({"timeout_seconds": 60, "cpu": "1", "memory": "512Mi", "output_max_bytes": 262_144, "work_mib": 256}),
            approval: "never".into(),
            warm: Some(warm),
            run_as: None,
            volumes: vec![],
            export: true,
        };
        SandboxEntry::from_manifest(&manifest)
            .unwrap()
            .with_warm_switch(true)
    }

    /// A starting row of a fresh world (the caller moves it on).
    async fn starting_row(pool: &sqlx::PgPool) -> store::WarmRow {
        use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
        insert_channel(pool, "c1", "none").await;
        let user = insert_user(pool, "alice", None, "active").await;
        let conv = Uuid::new_v4();
        sqlx::query("INSERT INTO conversation (id, channel_instance_id, conversation_ref) VALUES ($1, 'c1', $1::text)")
            .bind(conv)
            .execute(pool)
            .await
            .unwrap();
        let id = Uuid::new_v4();
        store::start_row(
            pool,
            &store::NewWarm {
                id,
                sandbox: "box",
                principal: user,
                conversation_id: conv,
                task_id: None,
                pod_name: "p",
                fingerprint: "fp",
                lifetime: s(3600),
            },
            store::Caps {
                per_principal: 5,
                task_per_principal: 5,
                total: 5,
            },
            Uuid::new_v4(),
            s(60),
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn only_a_poll_that_found_the_row_busy_counts_as_a_wait() {
        let (pool, _g) = kubeclaw_test_support::fresh_db().await;
        let row = starting_row(&pool).await;
        let before = sandbox::warm_waits("task");
        // A busy (starting) row that stays busy past the deadline: one counted wait, and it times out.
        let timed_out = wait_busy(
            &pool,
            row.id,
            &mut (Instant::now() + Duration::from_millis(300)),
            Duration::from_millis(300),
            true,
        )
        .await;
        assert!(timed_out);
        assert_eq!(sandbox::warm_waits("task"), before + 1);
        // A row that is free at the first poll never waited: nothing is counted.
        sqlx::query("UPDATE warm_sandbox SET state = 'ready' WHERE id = $1")
            .bind(row.id)
            .execute(&pool)
            .await
            .unwrap();
        let timed_out = wait_busy(
            &pool,
            row.id,
            &mut (Instant::now() + Duration::from_secs(5)),
            s(5),
            true,
        )
        .await;
        assert!(!timed_out);
        assert_eq!(sandbox::warm_waits("task"), before + 1);
    }

    #[test]
    fn a_task_sandbox_needs_a_scope_task_and_a_conversation_and_a_conversation_sandbox_has_no_task()
    {
        let task_box =
            entry(serde_json::json!({"idle_seconds": 900, "max_seconds": 3600, "scope": "task"}));
        let conv_box = entry(serde_json::json!({"idle_seconds": 900, "max_seconds": 3600}));
        let scope = Uuid::new_v4();
        let run = |scope_task, conversation| {
            ctx(
                crate::turn::TurnKind::AgentRun {
                    run: Uuid::new_v4(),
                    user_present: true,
                    depth: 0,
                    nest: false,
                    scope_task,
                    budget_root: None,
                },
                conversation,
            )
        };
        assert_eq!(
            scope_task(&task_box, &run(Some(scope), Uuid::new_v4())),
            Ok(Some(scope))
        );
        assert_eq!(
            scope_task(&task_box, &run(Some(scope), Uuid::nil())),
            Err("this sandbox needs a conversation")
        );
        assert_eq!(
            scope_task(&task_box, &run(None, Uuid::new_v4())),
            Err("available only in background runs")
        );
        assert_eq!(
            scope_task(
                &task_box,
                &ctx(crate::turn::TurnKind::Inbound, Uuid::new_v4())
            ),
            Err("available only in background runs")
        );
        assert_eq!(
            scope_task(&conv_box, &run(Some(scope), Uuid::new_v4())),
            Ok(None),
            "a conversation sandbox never takes the task"
        );
    }

    #[test]
    fn the_busy_wait_budget_is_600_s_for_a_task_pod_capped_by_the_call_timeout() {
        assert_eq!(busy_wait_budget(true, s(900)), s(600));
        assert_eq!(busy_wait_budget(true, s(30)), s(30));
        assert_eq!(busy_wait_budget(false, s(900)), s(30));
        assert_eq!(busy_wait_budget(false, s(10)), s(10));
    }

    #[test]
    fn move_wait_deadline_extends_only_while_moving() {
        let now = Instant::now();
        let deadline = now + s(30);
        assert_eq!(
            move_wait_deadline(deadline, now, None, s(30)),
            deadline,
            "no move"
        );
        assert_eq!(
            move_wait_deadline(deadline, now, Some(Duration::ZERO), s(1)),
            deadline,
            "a move ending before the deadline changes nothing"
        );
        assert_eq!(
            move_wait_deadline(deadline, now, Some(s(600)), s(30)),
            now + s(630),
            "a move ending after it: its end plus the budget"
        );
        assert_eq!(
            move_wait_deadline(now + s(5), now, Some(s(10)), s(1)),
            now + s(11)
        );
    }

    #[tokio::test]
    async fn a_waiter_keeps_waiting_while_the_holder_moves_and_stops_at_the_move_end() {
        let (pool, _g) = kubeclaw_test_support::fresh_db().await;
        let row = starting_row(&pool).await;
        sqlx::query(
            "UPDATE warm_sandbox SET moving_until = now() + interval '1 second' WHERE id = $1",
        )
        .bind(row.id)
        .execute(&pool)
        .await
        .unwrap();
        let started = Instant::now();
        let mut deadline = started + Duration::from_millis(100);
        assert!(
            wait_busy(
                &pool,
                row.id,
                &mut deadline,
                Duration::from_millis(100),
                false
            )
            .await
        );
        let waited = started.elapsed();
        assert!(
            waited >= Duration::from_millis(900),
            "kept waiting while moving: {waited:?}"
        );
        assert!(
            waited < Duration::from_secs(5),
            "bounded by the move: {waited:?}"
        );
    }

    #[test]
    fn the_poll_jitter_spans_plus_or_minus_25_percent() {
        assert_eq!(jittered_poll(0.0), Duration::from_micros(187_500));
        assert_eq!(jittered_poll(0.5), Duration::from_millis(250));
        assert_eq!(jittered_poll(1.0), Duration::from_micros(312_500));
    }

    #[test]
    fn start_errors_map_to_the_model_texts() {
        let class = |_: Uuid| "scratch".to_string();
        let text = |e: StartError| {
            let (outcome, code, text) = start_error_refusal(&e, &class).expect("a refusal");
            (outcome, code, text)
        };
        assert_eq!(
            text(StartError::TaskEnded),
            (
                "refused",
                FailureCode::ToolUnavailable,
                "the task has ended".into()
            )
        );
        assert_eq!(
            text(StartError::Gone),
            (
                "refused",
                FailureCode::ToolUnavailable,
                "the conversation no longer exists".into()
            )
        );
        assert_eq!(
            text(StartError::Busy),
            (
                "busy",
                FailureCode::ToolUnavailable,
                "the sandbox is busy; try again".into()
            )
        );
        assert_eq!(
            text(StartError::VolumeBusy(Uuid::nil())),
            (
                "busy",
                FailureCode::ToolUnavailable,
                "the volume 'scratch' is busy; try again".into()
            )
        );
        assert_eq!(
            text(StartError::CapExceeded(CapKind::PerPrincipal)),
            (
                "refused",
                FailureCode::QuotaExceeded,
                "too many warm sandboxes are running; try again later".into()
            )
        );
        assert!(start_error_refusal(&StartError::Exists, &class).is_none());
    }
}
