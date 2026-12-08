//! Principal lifecycle hooks (forgejo #99, docs/specs/2026-10-18-v2-principal-lifecycle-hooks.md): the event type here, the
//! delivery worker in the same file (Task 5). Distinct from `secrets::lifecycle`, which reaps services.

use crate::capability::{classify, CallContext, CallResult, CapabilityClient};
use chrono::{DateTime, Utc};
use futures::{FutureExt, StreamExt};
use kubeclaw_broker::KeyRing;
use kubeclaw_store::lifecycle_outbox::{self, OutboxRow};
use sqlx::PgPool;
use crate::supervise::PassResult;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;

/// The three principal-lifecycle events. Not a `turn::hooks::HookKind`: `run_hooks` matches on `HookKind`, so these are never
/// called from a turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LifecycleEvent {
    Disabled,
    Enabled,
    Erased,
}

impl LifecycleEvent {
    pub const ALL: [LifecycleEvent; 3] = [Self::Disabled, Self::Enabled, Self::Erased];

    /// The outbox `event` column value and the argument `event`.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Enabled => "enabled",
            Self::Erased => "erased",
        }
    }

    /// The reserved tool name a capability declares in `hooks[]` and is called with.
    pub fn reserved_name(&self) -> &'static str {
        match self {
            Self::Disabled => "kubeclaw/on_principal_disabled",
            Self::Enabled => "kubeclaw/on_principal_enabled",
            Self::Erased => "kubeclaw/on_principal_erased",
        }
    }

    /// The shared hook identity (both spellings live in `kubeclaw_store::hook_names`).
    pub fn hook(&self) -> kubeclaw_store::hook_names::HookKind {
        use kubeclaw_store::hook_names::HookKind;
        match self {
            Self::Disabled => HookKind::OnPrincipalDisabled,
            Self::Enabled => HookKind::OnPrincipalEnabled,
            Self::Erased => HookKind::OnPrincipalErased,
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|e| e.as_str() == s)
    }
}

/// How often the worker ticks. The first pass runs at once (rows left by a restart).
pub const LIFECYCLE_TICK: Duration = Duration::from_secs(5);
/// Rows leased per pass.
pub const LIFECYCLE_BATCH: i64 = 8;
/// How long a lease holds a row: longer than the worst case initialize + initialized + tools/call at the client's per-request timeout (`CAPABILITY_CALL_TIMEOUT`).
pub const LIFECYCLE_LEASE: Duration = Duration::from_secs(390);
/// Concurrent deliveries within one leased batch (the ordering guard already limits it to one row per (principal, capability)).
pub const DELIVERY_CONCURRENCY: usize = 8;
pub const LIFECYCLE_TOKEN_TTL: Duration = Duration::from_secs(60);
/// A failing row older than this is given up on (`max_age`).
pub const LIFECYCLE_MAX_AGE: chrono::Duration = chrono::Duration::days(7);

#[derive(Clone)]
pub struct LifecycleDeps {
    pub pool: PgPool,
    pub client: Arc<dyn CapabilityClient>,
    pub keyring: Arc<KeyRing>,
}

/// `min(5 s * 2^failed_before, 1 h)`; `failed_before` is the number of failures BEFORE the one being scheduled (0 after the
/// first failure).
pub fn backoff(failed_before: i32) -> chrono::Duration {
    let exp = failed_before.clamp(0, 20) as u32;
    chrono::Duration::seconds((5u64 << exp).min(3600) as i64)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FailureDecision {
    Retry {
        attempts: i32,
        next_attempt_at: DateTime<Utc>,
    },
    GiveUp,
}

/// What to do after an attempt FAILED. Pure: takes `now`. The decision only ever runs after an attempt, so a row that waited
/// behind an earlier one always gets at least one attempt even if it is already older than the window.
/// The give-up window is a parameter: lifecycle events keep `LIFECYCLE_MAX_AGE` (7 d), task events pass
/// `task::events::TASK_EVENT_MAX_AGE` (24 h).
pub fn on_failure_with(
    attempts_before: i32,
    occurred_at: DateTime<Utc>,
    now: DateTime<Utc>,
    max_age: chrono::Duration,
) -> FailureDecision {
    if now - occurred_at > max_age {
        FailureDecision::GiveUp
    } else {
        FailureDecision::Retry {
            attempts: attempts_before + 1,
            next_attempt_at: now + backoff(attempts_before),
        }
    }
}

/// `on_failure_with` at `LIFECYCLE_MAX_AGE` (7 days).
pub fn on_failure(
    attempts_before: i32,
    occurred_at: DateTime<Utc>,
    now: DateTime<Utc>,
) -> FailureDecision {
    on_failure_with(attempts_before, occurred_at, now, LIFECYCLE_MAX_AGE)
}

/// `Ok(())` for a JSON-RPC result whose `isError` is absent or false (the client maps an absent `isError` to `false`); otherwise
/// `Err(reason)` with a short fixed-shape token (`^[a-z0-9_]+$`) built from the error class only, never the capability's body.
pub fn delivery_outcome(result: &anyhow::Result<CallResult>) -> Result<(), String> {
    match result {
        Ok(r) if !r.is_error => Ok(()),
        Ok(_) => Err("tool_error".to_string()),
        Err(e) => Err(match classify(e) {
            Some((class, status)) => class.code(status),
            None => "error".to_string(),
        }),
    }
}

pub fn delivery_arguments(row: &OutboxRow) -> serde_json::Value {
    serde_json::json!({
        "principal": row.principal.to_string(),
        "event": row.event,
        "event_id": row.event_id.to_string(),
        "occurred_at": row.occurred_at.to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
    })
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct PassReport {
    pub delivered: u32,
    pub retried: u32,
    pub gave_up: u32,
    /// Outcomes dropped because this worker's lease had expired (someone else owns the row now).
    pub dropped: u32,
    pub errors: u32,
}

pub(crate) enum Outcome {
    Delivered,
    Retried,
    GaveUp,
    Dropped,
    Error,
}

/// A terminal mark plus its audit row in ONE transaction (verb `admin`, because the `authz_audit.verb` CHECK allows only
/// invoke/read/admin; resource `capability:<name>`; via `lifecycle`). `gave_up_reason` `None` marks the row delivered. Returns
/// `Ok(false)`, writing no audit row, when the lease was lost; an audit error rolls the mark back (the row is retried when
/// its lease expires).
async fn finish(
    deps: &LifecycleDeps,
    row: &OutboxRow,
    gave_up_reason: Option<&str>,
    attempts: i32,
) -> anyhow::Result<bool> {
    let mut tx = deps.pool.begin().await?;
    let changed = match gave_up_reason {
        None => lifecycle_outbox::mark_delivered(&mut *tx, row.id, row.leased_until).await?,
        Some(r) => lifecycle_outbox::mark_gave_up(&mut *tx, row.id, row.leased_until, r).await?,
    };
    if !changed {
        return Ok(false);
    }
    let outcome = match gave_up_reason {
        None => "delivered".to_string(),
        Some(r) => format!("gave_up:{r}"),
    };
    let reason = format!(
        "lifecycle:{} event_id={} outcome={outcome} attempts={attempts}",
        row.event, row.event_id
    );
    kubeclaw_store::audit::insert_audit(
        &mut *tx,
        row.principal,
        "admin",
        &format!("capability:{}", row.capability),
        "allow",
        &reason,
        Some("lifecycle"),
    )
    .await?;
    tx.commit().await?;
    Ok(true)
}

async fn give_up(deps: &LifecycleDeps, row: &OutboxRow, reason: &str, attempts: i32) -> Outcome {
    match finish(deps, row, Some(reason), attempts).await {
        Ok(true) => {
            crate::outbox_metrics::note_gave_up("lifecycle", 1);
            tracing::warn!(capability = %row.capability, event = %row.event, event_id = %row.event_id, reason, "lifecycle delivery given up");
            Outcome::GaveUp
        }
        Ok(false) => {
            tracing::warn!(
                id = row.id,
                "lifecycle lease expired before give-up; result dropped"
            );
            Outcome::Dropped
        }
        Err(e) => {
            tracing::error!(error = %e, id = row.id, "recording a lifecycle give-up failed");
            Outcome::Error
        }
    }
}

async fn deliver_one(deps: &LifecycleDeps, row: OutboxRow) -> Outcome {
    let Some(event) = LifecycleEvent::parse(&row.event) else {
        return give_up(deps, &row, "unknown_event", row.attempts).await;
    };
    let manifest = match kubeclaw_store::capability::load_capability_manifest(
        &deps.pool,
        &row.capability,
    )
    .await
    {
        Ok(m) => m,
        Err(e) => {
            // The lease expires and the row is retried: a DB blip must not give anything up.
            tracing::error!(error = %e, capability = %row.capability, "loading the capability for a lifecycle delivery failed");
            return Outcome::Error;
        }
    };
    let Some(manifest) = manifest else {
        return give_up(deps, &row, "capability_unregistered", row.attempts).await;
    };
    // The outbox row stores no hook string: the spelling is resolved from the manifest NOW (it may differ from enqueue time).
    let Some(hook_name) =
        kubeclaw_store::hook_names::declared_spelling(&manifest.hooks, event.hook())
    else {
        return give_up(deps, &row, "hook_not_declared", row.attempts).await;
    };
    let result = match deps
        .keyring
        .mint_lifecycle_identity(&row.capability, LIFECYCLE_TOKEN_TTL)
    {
        Ok(token) => {
            deps.client
                .call_tool(
                    &manifest.endpoint,
                    &token,
                    hook_name,
                    delivery_arguments(&row),
                    None,
                    &CallContext::default(),
                )
                .await
        }
        Err(e) => {
            tracing::warn!(error = ?e, capability = %row.capability, "minting the lifecycle identity failed");
            Err(anyhow::anyhow!("token mint failed"))
        }
    };
    let attempts_now = row.attempts + 1;
    match delivery_outcome(&result) {
        Ok(()) => match finish(deps, &row, None, attempts_now).await {
            Ok(true) => Outcome::Delivered,
            Ok(false) => {
                tracing::warn!(
                    id = row.id,
                    "lifecycle lease expired before the result was recorded; dropped"
                );
                Outcome::Dropped
            }
            Err(e) => {
                tracing::error!(error = %e, id = row.id, "recording a lifecycle delivery failed");
                Outcome::Error
            }
        },
        Err(reason) => match on_failure(row.attempts, row.occurred_at, Utc::now()) {
            FailureDecision::GiveUp => give_up(deps, &row, "max_age", attempts_now).await,
            FailureDecision::Retry {
                attempts,
                next_attempt_at,
            } => {
                match lifecycle_outbox::mark_retry(
                    &deps.pool,
                    row.id,
                    row.leased_until,
                    attempts,
                    next_attempt_at,
                    &reason,
                )
                .await
                {
                    Ok(true) => Outcome::Retried,
                    Ok(false) => {
                        tracing::warn!(
                            id = row.id,
                            "lifecycle lease expired before the retry was recorded; dropped"
                        );
                        Outcome::Dropped
                    }
                    Err(e) => {
                        tracing::error!(error = %e, id = row.id, "marking a lifecycle row for retry failed");
                        Outcome::Error
                    }
                }
            }
        },
    }
}

/// One pass: lease up to `LIFECYCLE_BATCH` due rows and deliver them with `DELIVERY_CONCURRENCY`.
pub async fn deliver_pass(deps: &LifecycleDeps) -> anyhow::Result<PassReport> {
    let rows = lifecycle_outbox::lease_due(
        &deps.pool,
        LIFECYCLE_BATCH,
        LIFECYCLE_LEASE.as_secs() as i64,
    )
    .await?;
    let outcomes: Vec<Outcome> = futures::stream::iter(rows)
        .map(|row| deliver_one(deps, row))
        .buffer_unordered(DELIVERY_CONCURRENCY)
        .collect()
        .await;
    let mut report = PassReport::default();
    for o in outcomes {
        match o {
            Outcome::Delivered => report.delivered += 1,
            Outcome::Retried => report.retried += 1,
            Outcome::GaveUp => report.gave_up += 1,
            Outcome::Dropped => report.dropped += 1,
            Outcome::Error => report.errors += 1,
        }
    }
    Ok(report)
}

/// Same loop shape as `secrets::lifecycle::spawn_service_reaper_with_interval`: the first pass at once, a panic inside a pass is
/// logged and the loop continues.
pub fn spawn_lifecycle_worker(deps: LifecycleDeps, every: Duration) -> tokio::task::JoinHandle<()> {
    crate::supervise::spawn_loop("lifecycle_worker", move |handle| async move {
        let mut tick = tokio::time::interval(every);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            match AssertUnwindSafe(deliver_pass(&deps)).catch_unwind().await {
                Ok(Ok(report)) => {
                    handle.pass(PassResult::Ok);
                    if report != PassReport::default() {
                        tracing::info!(?report, "lifecycle delivery pass");
                    }
                }
                Ok(Err(e)) => {
                    handle.pass(PassResult::Failed);
                    tracing::error!(error = %e, "lifecycle delivery pass failed")
                }
                Err(panic) => {
                    handle.pass(PassResult::Panicked);
                    tracing::error!(
                        panic = %crate::panic_message(&*panic),
                        "lifecycle delivery pass panicked; continuing"
                    )
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_event_names_and_reserved_names_are_exact() {
        assert_eq!(LifecycleEvent::Disabled.as_str(), "disabled");
        assert_eq!(LifecycleEvent::Enabled.as_str(), "enabled");
        assert_eq!(LifecycleEvent::Erased.as_str(), "erased");
        assert_eq!(
            LifecycleEvent::Disabled.reserved_name(),
            "kubeclaw/on_principal_disabled"
        );
        assert_eq!(
            LifecycleEvent::Enabled.reserved_name(),
            "kubeclaw/on_principal_enabled"
        );
        assert_eq!(
            LifecycleEvent::Erased.reserved_name(),
            "kubeclaw/on_principal_erased"
        );
        for e in LifecycleEvent::ALL {
            assert_eq!(LifecycleEvent::parse(e.as_str()), Some(e));
        }
        assert_eq!(LifecycleEvent::parse("deleted"), None);
        assert_eq!(LifecycleEvent::parse(""), None);
    }

    /// The store knows the events as strings (it cannot depend on this crate); this pins the two lists together.
    #[test]
    fn the_enum_agrees_with_the_stores_event_list_and_hook_names() {
        let ours: Vec<&str> = LifecycleEvent::ALL
            .iter()
            .map(LifecycleEvent::as_str)
            .collect();
        assert_eq!(ours, kubeclaw_store::lifecycle_outbox::EVENTS.to_vec());
        for e in LifecycleEvent::ALL {
            assert_eq!(
                kubeclaw_store::lifecycle_outbox::hook_names(e.as_str()),
                Some(e.hook().spellings())
            );
        }
    }

    /// Hidden from the model like every `kubeclaw/` name, by the one admission rule the turn loop and the gateway share.
    #[test]
    fn lifecycle_hooks_are_never_offered_to_the_model() {
        let mut tools: Vec<crate::capability::McpTool> = LifecycleEvent::ALL
            .iter()
            .map(|e| crate::capability::McpTool {
                name: e.reserved_name().to_string(),
                description: String::new(),
                input_schema: serde_json::json!({"type": "object"}), title: None, output_schema: None, annotations: None,
            })
            .collect();
        for n in kubeclaw_store::hook_names::HookKind::OnTaskComplete.spellings() {
            tools.push(crate::capability::McpTool {
                name: n.to_string(),
                description: String::new(),
                input_schema: serde_json::json!({"type": "object"}), title: None, output_schema: None, annotations: None,
            });
        }
        tools.push(crate::capability::McpTool {
            name: "echo".into(),
            description: String::new(),
            input_schema: serde_json::json!({"type": "object"}), title: None, output_schema: None, annotations: None,
        });
        let admitted = crate::capability::tool_policy::admit_capability_tools("cap", None, tools);
        let names: Vec<&str> = admitted.kept.iter().map(|(q, _)| q.as_str()).collect();
        assert_eq!(
            names,
            vec!["cap__echo"],
            "control: the ordinary tool stays, the three lifecycle hooks and both task_complete spellings are dropped"
        );
    }

    use chrono::{Duration as Cd, TimeZone, Utc};

    fn at(secs: i64) -> chrono::DateTime<Utc> {
        Utc.timestamp_opt(1_800_000_000 + secs, 0).unwrap()
    }

    #[test]
    fn the_backoff_schedule_doubles_from_five_seconds_and_caps_at_one_hour() {
        let secs: Vec<i64> = (0..12).map(|n| backoff(n).num_seconds()).collect();
        assert_eq!(
            secs,
            vec![5, 10, 20, 40, 80, 160, 320, 640, 1280, 2560, 3600, 3600]
        );
        assert_eq!(backoff(1_000_000).num_seconds(), 3600, "no shift overflow");
        assert_eq!(
            backoff(-3).num_seconds(),
            5,
            "a negative count is treated as zero"
        );
    }

    #[test]
    fn a_failure_retries_with_the_next_backoff_until_the_row_is_older_than_seven_days() {
        let occurred = at(0);
        let now = at(100);
        assert_eq!(
            on_failure(0, occurred, now),
            FailureDecision::Retry {
                attempts: 1,
                next_attempt_at: now + Cd::seconds(5)
            }
        );
        assert_eq!(
            on_failure(3, occurred, now),
            FailureDecision::Retry {
                attempts: 4,
                next_attempt_at: now + Cd::seconds(40)
            }
        );
        // exactly seven days is NOT older than seven days
        assert!(matches!(
            on_failure(5, occurred, occurred + Cd::days(7)),
            FailureDecision::Retry { .. }
        ));
        assert_eq!(
            on_failure(5, occurred, occurred + Cd::days(7) + Cd::seconds(1)),
            FailureDecision::GiveUp
        );
        // a never-attempted row past seven days still got its one attempt (the decision only runs after it) and then gives up
        assert_eq!(
            on_failure(0, occurred, occurred + Cd::days(8)),
            FailureDecision::GiveUp
        );
    }

    #[test]
    fn on_failure_with_takes_the_window_and_on_failure_is_the_seven_day_case() {
        let occurred = at(0);
        // the 24 h window of task events
        let day = Cd::hours(24);
        assert!(matches!(
            on_failure_with(2, occurred, occurred + Cd::hours(23) + Cd::minutes(59), day),
            FailureDecision::Retry { attempts: 3, .. }
        ));
        assert_eq!(
            on_failure_with(2, occurred, occurred + Cd::hours(24) + Cd::minutes(1), day),
            FailureDecision::GiveUp
        );
        // exactly at the boundary is still a retry (strictly greater gives up)
        assert!(matches!(
            on_failure_with(0, occurred, occurred + day, day),
            FailureDecision::Retry { .. }
        ));
        // a never-attempted row already older than the window still gets its one attempt: the decision only runs AFTER an attempt
        assert_eq!(
            on_failure_with(0, occurred, occurred + Cd::days(3), day),
            FailureDecision::GiveUp
        );
        // the retry schedule is the lifecycle one
        let now = occurred + Cd::seconds(10);
        assert_eq!(
            on_failure_with(3, occurred, now, day),
            FailureDecision::Retry {
                attempts: 4,
                next_attempt_at: now + backoff(3)
            }
        );
        // lifecycle unchanged: 25 h is still a retry for on_failure, 7 d + 1 s is not
        assert!(matches!(
            on_failure(0, occurred, occurred + Cd::hours(25)),
            FailureDecision::Retry { .. }
        ));
        assert_eq!(
            on_failure(0, occurred, occurred + Cd::days(7) + Cd::seconds(1)),
            FailureDecision::GiveUp
        );
        assert_eq!(
            on_failure(4, occurred, occurred + Cd::days(2)),
            on_failure_with(4, occurred, occurred + Cd::days(2), LIFECYCLE_MAX_AGE)
        );
    }

    #[test]
    fn success_is_a_result_without_is_error_and_every_failure_has_a_fixed_shape_reason() {
        use crate::capability::{CallResult, CapabilityError, ErrorClass};
        let ok = Ok(CallResult {
            content: serde_json::json!([]),
            is_error: false, structured_content: None,
        });
        assert_eq!(delivery_outcome(&ok), Ok(()));
        let tool_err = Ok(CallResult {
            content: serde_json::json!([{"type":"text","text":"SECRET body"}]),
            is_error: true, structured_content: None,
        });
        assert_eq!(delivery_outcome(&tool_err), Err("tool_error".to_string()));
        let http = Err(CapabilityError::err(
            ErrorClass::Http5xx,
            Some(503),
            "http://internal:8080/mcp said no",
        ));
        assert_eq!(delivery_outcome(&http), Err("http_503".to_string()));
        let rpc = Err(CapabilityError::err(ErrorClass::McpError, None, "boom"));
        assert_eq!(delivery_outcome(&rpc), Err("mcp_error".to_string()));
        let plain: anyhow::Result<CallResult> =
            Err(anyhow::anyhow!("no class here, and a body: SECRET"));
        assert_eq!(delivery_outcome(&plain), Err("error".to_string()));
        for r in [&tool_err, &http, &rpc, &plain] {
            let reason = delivery_outcome(r).unwrap_err();
            assert!(
                reason
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
                "{reason}"
            );
        }
    }

    /// Drift pin (#131): the real builder's output validates against `hook-lifecycle-args.schema.json`, for every event.
    #[test]
    fn delivery_arguments_validate_against_the_lifecycle_schema() {
        for e in LifecycleEvent::ALL {
            let row = kubeclaw_store::lifecycle_outbox::OutboxRow {
                id: 1,
                event_id: uuid::Uuid::new_v4(),
                principal: uuid::Uuid::new_v4(),
                event: e.as_str().into(),
                capability: "echo".into(),
                occurred_at: Utc.timestamp_opt(1_800_000_000, 0).unwrap(),
                attempts: 0,
                leased_until: Utc::now(),
            };
            kubeclaw_proto::validate(
                kubeclaw_proto::SchemaKind::HookLifecycleArgs,
                &delivery_arguments(&row),
            )
            .unwrap_or_else(|err| panic!("{}: {err}", e.as_str()));
        }
    }

    #[test]
    fn the_arguments_are_exactly_principal_event_event_id_occurred_at() {
        let row = kubeclaw_store::lifecycle_outbox::OutboxRow {
            id: 1,
            event_id: uuid::Uuid::from_u128(2),
            principal: uuid::Uuid::from_u128(3),
            event: "erased".into(),
            capability: "echo".into(),
            occurred_at: Utc.timestamp_opt(1_800_000_000, 123_456_000).unwrap(),
            attempts: 0,
            leased_until: Utc::now(),
        };
        assert_eq!(
            delivery_arguments(&row),
            serde_json::json!({
                "principal": "00000000-0000-0000-0000-000000000003",
                "event": "erased",
                "event_id": "00000000-0000-0000-0000-000000000002",
                "occurred_at": "2027-01-15T08:00:00.123456Z",
            })
        );
    }

    #[test]
    fn the_constants_are_the_specified_values() {
        assert_eq!(LIFECYCLE_TICK, std::time::Duration::from_secs(5));
        assert_eq!(LIFECYCLE_BATCH, 8);
        assert_eq!(LIFECYCLE_LEASE, std::time::Duration::from_secs(390));
        assert_eq!(DELIVERY_CONCURRENCY, 8);
        assert_eq!(LIFECYCLE_TOKEN_TTL, std::time::Duration::from_secs(60));
        assert_eq!(LIFECYCLE_MAX_AGE, Cd::days(7));
        // a batch is one wave inside the lease: three client round trips at `CAPABILITY_CALL_TIMEOUT` each fit
        assert!(
            LIFECYCLE_LEASE
                >= 3 * crate::capability::CAPABILITY_CALL_TIMEOUT
                    + std::time::Duration::from_secs(30)
        );
    }
}
