//! The per-call target scope claim (docs/specs/2026-12-24-v2-task-target-scope.md): read once when a call is admitted, carried to
//! every mint of that call. A scope that cannot be read refuses the call; it is never downgraded to an unscoped one.

use super::{TurnContext, TurnDeps};
use kubeclaw_broker::{ScopeClaim, TargetScope};
use kubeclaw_store::task::TaskId;
use serde_json::Value;
use std::sync::Arc;
use uuid::Uuid;

/// The model-visible text of a call refused because its task's scope could not be read.
pub(crate) const SCOPE_LOOKUP_REFUSAL: &str =
    "This task's target scope could not be checked, so the call was not started.";
/// The model-visible text of a call refused because its scoped credentials do not fit the token ceiling.
pub(crate) const SCOPE_MINT_REFUSAL: &str =
    "The task's credentials are too large to issue, so the call was not started.";

/// The model-visible text of a call refused because its task's network policies could not be ensured.
pub(crate) const SCOPE_POLICY_FAILED_REFUSAL: &str =
    "The task's network rules could not be applied, so the tool was not started.";
/// The model-visible text of a call refused because a target of its scope is inside the operator's deny ranges or outside its allow-list.
pub(crate) const SCOPE_TARGET_DENIED_REFUSAL: &str =
    "The task's target scope no longer fits the operator's network rules; the tool was not started.";

/// The model-visible text of a call refused because it needs network access outside the broker (an operator egress profile pod).
pub(crate) const SCOPE_PROFILE_REFUSAL: &str =
    "This tool needs network access outside the broker, which a task with a target scope may not have on this install; it was not started.";
/// The model-visible text of a call refused because its sandbox pod is shared with other work.
pub(crate) const SCOPE_SHARED_SANDBOX_REFUSAL: &str =
    "This sandbox is shared with other work and cannot be used in a task with a target scope; it was not started.";

/// What refuses a scoped call to an operator-profile pod at admission (docs/specs/2026-12-24-v2-task-target-scope.md, 6.9): a pod
/// shared with other work (a conversation warm sandbox) is refused in both gate states; any other profile pod is refused only while
/// `KUBECLAW_TASK_NETWORK_POLICIES` is off (with it on, the runner confines the pod under the task's policy or refuses the call itself).
pub(crate) fn profile_pod_refusal(
    deps: &TurnDeps,
    entry_is_conversation_warm: bool,
) -> Option<(&'static str, crate::target_scope_metrics::ScopedRefusal)> {
    use crate::target_scope_metrics::ScopedRefusal;
    if entry_is_conversation_warm {
        return Some((SCOPE_SHARED_SANDBOX_REFUSAL, ScopedRefusal::ConversationPod));
    }
    (!deps.turn_control.task_network_policies())
        .then_some((SCOPE_PROFILE_REFUSAL, ScopedRefusal::ProfilePod))
}

/// The fingerprint a warm row is claimed and started under: the sandbox's own, plus, for a `profile` pod (`profile_posture` is
/// `Some`), the operator profile's posture (`Profile::posture`) and the call's scope claim. The posture makes the first claim after a
/// reload that changed the pod's profile find a mismatch, stop the old pod and start one under the new profile; it is content-derived, so
/// replicas reading the same file agree. The claim: a profile pod starts under the task policy and label of one claim, so a call under
/// a different claim, scoped or not, finds a fingerprint mismatch, stops the old pod and starts its own, and a scoped call is never served
/// by a pod started under another claim. A `broker` or `none` pod holds no claim-bound credential (no token is mounted, and each exec
/// carries only its own command) and its egress ignores both, so it keeps the bare fingerprint and is reused across scoped and unscoped
/// calls.
pub(crate) fn warm_fingerprint(
    entry_fingerprint: String,
    claim: &ScopeClaim,
    profile_posture: Option<&str>,
) -> String {
    let Some(posture) = profile_posture else {
        return entry_fingerprint;
    };
    match claim {
        ScopeClaim::Scoped { root, scope } => {
            format!(
                "{entry_fingerprint}|egress:{posture}|scope:{root}:{}",
                crate::jobs::k8s::scope_policy::scope_hash(scope, &[])
            )
        }
        // unscoped: a profile pod started for an unscoped call carries the profile posture and no scope
        ScopeClaim::Unscoped => format!("{entry_fingerprint}|egress:{posture}"),
    }
}

/// Whether a claim carries a target scope.
pub(crate) fn is_scoped(claim: &ScopeClaim) -> bool {
    matches!(claim, ScopeClaim::Scoped { .. })
}

/// What the lookup of a call's scope found.
#[derive(Debug)]
pub(crate) enum ScopeLookup {
    Claim(ScopeClaim),
    /// The scope could not be read or parsed: the call must be refused.
    Failed,
}

/// Whether a mint error is the scoped token ceiling (the call is refused with [`SCOPE_MINT_REFUSAL`], never retried unscoped).
pub(crate) fn is_mint_oversize(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<kubeclaw_broker::ScopedTokenTooLarge>()
        .is_some()
}

/// The claim of a call of `ctx`: a context that is not a run, or a run without a scope task, is `Unscoped` and reads nothing; a run
/// with one reads that task's row.
pub(crate) async fn scope_claim_for(deps: &TurnDeps, ctx: &TurnContext) -> ScopeLookup {
    scope_claim_with(ctx, |task| async move {
        kubeclaw_store::task::target_scope_lookup(&deps.pool, TaskId(task)).await
    })
    .await
}

/// The answer of a scope reader: no row, a row without a scope, or a row with `(root, stored scope)`.
type Stored = Option<Option<(Uuid, Value)>>;

/// [`scope_claim_for`] over any reader of a task's stored scope (the store function in production).
pub(crate) async fn scope_claim_with<F, Fut>(ctx: &TurnContext, read: F) -> ScopeLookup
where
    F: FnOnce(Uuid) -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<Stored>>,
{
    let Some(task) = ctx.scope_task() else {
        // unscoped: a context that is not a run, or a run without a scope task, has no engagement to keep
        return ScopeLookup::Claim(ScopeClaim::Unscoped);
    };
    match read(task).await {
        Ok(None) => {
            tracing::error!(task = %task, "a run's scope task is gone: the call is refused");
            ScopeLookup::Failed
        }
        // unscoped: the run's task row exists and carries no scope
        Ok(Some(None)) => ScopeLookup::Claim(ScopeClaim::Unscoped),
        Ok(Some(Some((root, stored)))) => match TargetScope::parse(&stored) {
            // Re-canonicalised: the stored jsonb is never forwarded as it was read.
            Ok(scope) => ScopeLookup::Claim(ScopeClaim::Scoped {
                root,
                scope: Arc::new(scope),
            }),
            Err(error) => {
                tracing::error!(%error, task = %task, "a task's stored target scope does not parse: the call is refused");
                ScopeLookup::Failed
            }
        },
        Err(error) => {
            tracing::error!(?error, task = %task, "reading a task's target scope failed: the call is refused");
            ScopeLookup::Failed
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turn::TurnKind;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn run_ctx(scope_task: Option<Uuid>) -> TurnContext {
        let mut ctx = turn_ctx();
        ctx.kind = TurnKind::AgentRun {
            run: Uuid::new_v4(),
            user_present: false,
            depth: 0,
            nest: false,
            scope_task,
            budget_root: None,
        };
        ctx
    }

    fn turn_ctx() -> TurnContext {
        TurnContext {
            started_via: None,
            kind: TurnKind::Inbound,
            native_identity: None,
            native_message_id: None,
            origin: Default::default(),
            conversation: crate::ids::ConversationId(Uuid::new_v4()),
            principal: kubeclaw_store::PrincipalId(Uuid::new_v4()),
            channel_instance: "chan-1".into(),
            conversation_ref: "conv-1".into(),
            turn_id: crate::ids::TurnId("turn-1".into()),
        }
    }

    fn scope_json() -> Value {
        serde_json::json!({"targets": [{"host": "a.example.com"}]})
    }

    async fn lookup(
        ctx: &TurnContext,
        answer: anyhow::Result<super::Stored>,
        reads: &AtomicUsize,
    ) -> ScopeLookup {
        scope_claim_with(ctx, |_| async {
            reads.fetch_add(1, Ordering::SeqCst);
            answer
        })
        .await
    }

    #[tokio::test]
    async fn scope_claim_for_call_table() {
        let reads = AtomicUsize::new(0);
        let task = Uuid::new_v4();
        let root = Uuid::new_v4();
        // A context that is not a run reads nothing.
        let turn = turn_ctx();
        assert!(matches!(
            lookup(&turn, Ok(Some(Some((root, scope_json())))), &reads).await,
            ScopeLookup::Claim(ScopeClaim::Unscoped)
        ));
        // A run without a scope task reads nothing.
        assert!(matches!(
            lookup(&run_ctx(None), Ok(Some(Some((root, scope_json())))), &reads).await,
            ScopeLookup::Claim(ScopeClaim::Unscoped)
        ));
        assert_eq!(
            reads.load(Ordering::SeqCst),
            0,
            "no read without a scope task"
        );
        // An unscoped row.
        assert!(matches!(
            lookup(&run_ctx(Some(task)), Ok(Some(None)), &reads).await,
            ScopeLookup::Claim(ScopeClaim::Unscoped)
        ));
        assert_eq!(reads.load(Ordering::SeqCst), 1);
        // A missing row fails.
        assert!(matches!(
            lookup(&run_ctx(Some(task)), Ok(None), &reads).await,
            ScopeLookup::Failed
        ));
        // A scoped row: the root and the canonical scope.
        match lookup(
            &run_ctx(Some(task)),
            Ok(Some(Some((root, scope_json())))),
            &reads,
        )
        .await
        {
            ScopeLookup::Claim(ScopeClaim::Scoped { root: r, scope }) => {
                assert_eq!(r, root);
                assert_eq!(
                    scope.canonical_json(),
                    TargetScope::parse(&scope_json()).unwrap().canonical_json()
                );
            }
            other => panic!("{other:?}"),
        }
        // A database error and an unparsable stored value fail; they never become unscoped.
        assert!(matches!(
            lookup(
                &run_ctx(Some(task)),
                Err(anyhow::anyhow!("db down")),
                &reads
            )
            .await,
            ScopeLookup::Failed
        ));
        assert!(matches!(
            lookup(
                &run_ctx(Some(task)),
                Ok(Some(Some((root, serde_json::json!({"targets": "x"}))))),
                &reads
            )
            .await,
            ScopeLookup::Failed
        ));
    }

    #[test]
    fn the_oversize_mint_error_is_recognised_through_context() {
        let e = anyhow::Error::new(kubeclaw_broker::ScopedTokenTooLarge {
            len: 20000,
            max: 16384,
        })
        .context("minting");
        assert!(is_mint_oversize(&e));
        assert!(
            !is_mint_oversize(&anyhow::anyhow!(
                "scoped token too large: 20000 bytes (maximum 16384)"
            )),
            "the text alone is not the type"
        );
        assert!(!is_mint_oversize(&anyhow::anyhow!("keyring failed")));
    }

    #[test]
    fn the_scope_is_read_once_per_call() {
        // The one production lookup is the admission step; every mint of the call reads the claim it produced.
        let src = include_str!("mod.rs");
        let production = src
            .split("#[cfg(test)]\nmod claims_site_tests")
            .next()
            .unwrap();
        assert_eq!(production.matches("scope::scope_claim_for(").count(), 1);
    }

    #[test]
    fn warm_fingerprint_carries_the_profile_posture_of_a_profile_pod_only() {
        let scoped = ScopeClaim::Scoped {
            root: uuid::Uuid::from_u128(7),
            scope: std::sync::Arc::new(
                kubeclaw_broker::TargetScope::parse(
                    &serde_json::json!({"targets": [{"host": "a.example.test"}]}),
                )
                .unwrap(),
            ),
        };
        assert_eq!(
            warm_fingerprint("fp".into(), &ScopeClaim::Unscoped, None),
            "fp"
        );
        assert_eq!(
            warm_fingerprint("fp".into(), &scoped, None),
            "fp",
            "a broker or none pod ignores the claim"
        );
        assert_eq!(
            warm_fingerprint("fp".into(), &ScopeClaim::Unscoped, Some("abc")),
            "fp|egress:abc"
        );
        let s = warm_fingerprint("fp".into(), &scoped, Some("abc"));
        assert!(
            s.starts_with("fp|egress:abc|scope:00000000-0000-0000-0000-000000000007:"),
            "{s}"
        );
        assert_ne!(
            warm_fingerprint("fp".into(), &ScopeClaim::Unscoped, Some("abd")),
            "fp|egress:abc",
            "a new posture mismatches"
        );
    }
}
