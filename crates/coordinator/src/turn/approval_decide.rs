//! What every surface that decides a live approval has in common (plan R8 tasks 4 and 5): the facts `decide_live` records beside the
//! decision, and the decisions of the chat surfaces. The row's conditional write is the only authority; a decider of the owner's own
//! process additionally wakes the waiting gate and announces ([`super::approval_wait::decided_here`]).

use kubeclaw_store::approval_request::{
    self, Check, Decider, LiveDecision, LiveOutcome, ParkedDecision,
};
use uuid::Uuid;

use super::approval::{code_hash, Decision, Surface};
use super::approval_wait::decided_here;
use super::control::{Owner, TurnControl};

/// The facts of a decision `decide_live` records: how it was made, who is named in the audit row and why.
pub struct Fields {
    pub decision: ParkedDecision,
    pub resolution: &'static str,
    pub via: String,
    pub audit_reason: &'static str,
}

impl Fields {
    /// `channel_instance` names the audit `via` of a chat decision; the other surfaces ignore it.
    pub fn of(decision: Decision, surface: &Surface, channel_instance: &str) -> Self {
        let audit_reason = match (decision, surface) {
            (Decision::Approve, _) => "approved",
            (Decision::Deny, Surface::Admin(_)) => "operator_denied",
            (Decision::Deny, Surface::Delegate(_)) => "delegate_denied",
            (Decision::Deny, _) => "declined",
        };
        Fields {
            decision: match decision {
                Decision::Approve => ParkedDecision::Approve,
                Decision::Deny => ParkedDecision::Deny,
            },
            resolution: surface.resolution().as_str(),
            via: surface.via(channel_instance),
            audit_reason,
        }
    }

    pub fn live<'a>(
        &'a self,
        id: Uuid,
        decider: Decider,
        check: Check<'a>,
        digest: Option<&'a str>,
    ) -> LiveDecision<'a> {
        LiveDecision {
            id,
            decision: self.decision,
            decider,
            check,
            digest,
            resolution: self.resolution,
            via: &self.via,
            audit_reason: self.audit_reason,
        }
    }
}

/// A structured control (`approval_id` and the digest the user saw) of a chat conversation. True when this call decided the approval;
/// every other answer, a database error included, is a refusal and the approval stays pending.
pub async fn decide_control(
    deps: &super::TurnDeps,
    instance: &str,
    conversation_ref: &str,
    owner: &Owner,
    approval_id: &str,
    arguments_sha256: &str,
    decision: Decision,
) -> bool {
    // A malformed id or an empty digest can never match.
    let Ok(id) = Uuid::parse_str(approval_id) else {
        return false;
    };
    if arguments_sha256.is_empty() {
        return false;
    }
    let (principal, subject) = owner.parts();
    let fields = Fields::of(decision, &Surface::Channel, instance);
    let check = Check::Channel {
        instance,
        conversation_ref,
        subject,
    };
    let live = fields.live(
        id,
        Decider::Owner(principal.0),
        check,
        Some(arguments_sha256),
    );
    settle(&deps.turn_control, &deps.pool, &live).await
}

/// `/approve CODE` or `/deny CODE` for a LIVE request: found by the stored code hash among this owner's pending requests of exactly this
/// instance and conversation, then decided with the stored digest (the code names the request). False for every other case, including a
/// parked match (its own path decides it) and a database error: the caller answers the one failure text.
pub async fn decide_live_code(
    deps: &super::TurnDeps,
    instance: &str,
    conversation_ref: &str,
    owner: &Owner,
    code: &str,
    decision: Decision,
) -> bool {
    let (principal, subject) = owner.parts();
    let hash = code_hash(&code.to_ascii_uppercase());
    let found = match approval_request::find_pending_by_code(
        &deps.pool,
        &hash,
        instance,
        conversation_ref,
        principal.0,
        subject,
    )
    .await
    {
        Ok(Some(m)) if !m.parked => m,
        Ok(_) => return false,
        Err(error) => {
            tracing::warn!(?error, instance_id = %instance, "looking up a live approval by code failed");
            return false;
        }
    };
    let fields = Fields::of(decision, &Surface::Channel, instance);
    let check = Check::Code {
        instance,
        conversation_ref,
        principal: principal.0,
        subject,
        code_hash: &hash,
    };
    let live = fields.live(found.id, Decider::Owner(principal.0), check, None);
    settle(&deps.turn_control, &deps.pool, &live).await
}

/// Runs the decision; on a commit wakes and announces here. Nothing about the code or the digest is logged.
async fn settle(turns: &TurnControl, pool: &sqlx::PgPool, live: &LiveDecision<'_>) -> bool {
    match approval_request::decide_live(pool, live).await {
        Ok(LiveOutcome::Decided(row)) => {
            decided_here(turns, pool, &row);
            true
        }
        Ok(_) => false,
        Err(error) => {
            tracing::warn!(?error, approval_id = %live.id, "deciding an approval from the channel failed; it stays pending");
            false
        }
    }
}
