//! `kubeclaw/link_device` and the redemption of link codes (docs/specs/2026-10-09-v2-device-bound-identity.md section 8).
use crate::turn::tools::{BuiltinTool, CallMeta};
use crate::turn::{TurnContext, TurnDeps};
use kubeclaw_policy::{AuthzRequest, Decision, PolicyEngine, ResourceRef, Verb};
use kubeclaw_proto::channel::Inbound;
use kubeclaw_store::audit::insert_identity_audit;
use kubeclaw_store::link_code::{self, IssueError, RefuseReason, Step1, Step2};
use kubeclaw_store::{ChannelInstanceId, PrincipalId, Verification};
use sqlx::PgPool;
use std::sync::Arc;
use uuid::Uuid;
use crate::turn::tools::user_bail;

pub const LINK_DEVICE_TOOL: &str = "kubeclaw/link_device";
const GENERIC_REFUSAL: &str = "this device identity cannot be linked";
const TOO_MANY_MESSAGE: &str = "too many link codes; wait and try again";
const IDENTITY_LINK_RESOURCE: &str = "identity:link";
pub const CONSENT_PROMPT_TEMPLATE: &str =
    "This will link this device to account {username}. Reply YES within 2 minutes to confirm.";
pub const LINKED_TEXT: &str = "This account is now linked.";
pub const LINK_CODE_REFUSED_MESSAGE: &str = "this link code could not be redeemed";
pub const LINK_CODE_BURNED_MESSAGE: &str =
    "this link code was invalidated; request a new one and send it in a direct message";

pub fn consent_prompt(username: &str) -> String {
    CONSENT_PROMPT_TEMPLATE.replace("{username}", username)
}

/// A declared native identity: the ONE shared rule (D18) plus no pre-namespaced `channel:` prefix.
pub fn declared_identity_ok(s: &str) -> bool {
    crate::channel::valid_native(s) && !s.starts_with("channel:")
}

/// The normalised code if `text` has the shape of one. Bounded: anything over 64 bytes is never a code (a huge message is not scanned).
pub fn shape_matches(text: &str) -> Option<String> {
    if text.len() > 64 {
        return None;
    }
    link_code::normalise_code(text)
}

pub fn is_affirmation(text: &str) -> bool {
    text.trim().eq_ignore_ascii_case("yes")
}

fn via(instance_id: &str) -> String {
    format!("channel:{instance_id}")
}

async fn audit(pool: &PgPool, principal: Option<Uuid>, verdict: &str, reason: &str, via: &str) {
    audit_on(
        pool,
        IDENTITY_LINK_RESOURCE,
        principal,
        verdict,
        reason,
        via,
    )
    .await
}

async fn audit_on(
    pool: &PgPool,
    resource: &str,
    principal: Option<Uuid>,
    verdict: &str,
    reason: &str,
    via: &str,
) {
    if let Err(e) =
        insert_identity_audit(pool, principal, resource, verdict, reason, Some(via)).await
    {
        tracing::error!(error = %e, "writing a link-code audit row failed");
    }
}

/// The request tool. Principal, calling channel and conversation come ONLY from the turn context, never from arguments.
pub struct LinkDeviceBuiltin {
    pool: PgPool,
    policy: Arc<dyn PolicyEngine + Send + Sync>,
}

impl LinkDeviceBuiltin {
    pub fn new(pool: PgPool, policy: Arc<dyn PolicyEngine + Send + Sync>) -> Self {
        LinkDeviceBuiltin { pool, policy }
    }
}

#[async_trait::async_trait]
impl BuiltinTool for LinkDeviceBuiltin {
    fn name(&self) -> &'static str {
        LINK_DEVICE_TOOL
    }
    fn description(&self) -> &'static str {
        "Request a one-time code that links a user's device identity on a device-bound channel to THEIR account. The user sends the code as a normal DM from that device. Never include the code in a log or share it."
    }
    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "required": ["channel_instance", "native_identity"],
            "properties": {
                "channel_instance": {"type": "string"},
                "native_identity": {"type": "string", "description": "the user's own account id on that transport"}
            }
        })
    }
    async fn call(
        &self,
        ctx: &TurnContext,
        arguments: serde_json::Value,
        _meta: CallMeta,
    ) -> anyhow::Result<serde_json::Value> {
        let requester = ctx.principal.0;
        let via = via(&ctx.channel_instance);
        // (1) Only a strongly-verified channel may request a code: a weak channel's say-so is exactly what the code defends against.
        let strong = matches!(
            kubeclaw_store::channel_verification(&self.pool, &ctx.channel_instance).await,
            Ok(Verification::OidcJwt | Verification::MatrixEvent | Verification::SignedWebhook)
        );
        if !strong {
            audit(
                &self.pool,
                Some(requester),
                "deny",
                "request_refused;weak_channel",
                &via,
            )
            .await;
            user_bail!("this tool is not available on this channel");
        }
        // Only a human requester may link a device (a service principal is refused like a missing grant).
        let human: bool = sqlx::query_scalar(
            r#"SELECT EXISTS(SELECT 1 FROM "user" WHERE id = $1 AND kind = 'human')"#,
        )
        .bind(requester)
        .fetch_one(&self.pool)
        .await?;
        if !human {
            audit(
                &self.pool,
                Some(requester),
                "deny",
                "request_refused;not_permitted",
                &via,
            )
            .await;
            user_bail!("not permitted");
        }
        // (2) The CALLING channel's ceiling applies.
        let allowed = self
            .policy
            .authorize(&AuthzRequest {
                principal: ctx.principal,
                verb: Verb::Invoke,
                resource: ResourceRef(IDENTITY_LINK_RESOURCE.to_string()),
                channel: Some(ChannelInstanceId(ctx.channel_instance.clone())),
                via: None,
                rationale: None,
                agent_run: None,
            })
            .await?;
        if !matches!(allowed, Decision::Allow) {
            audit(
                &self.pool,
                Some(requester),
                "deny",
                "request_refused;not_permitted",
                &via,
            )
            .await;
            user_bail!("not permitted");
        }
        // (3) Arguments. Every malformed / unknown / ineligible case shares ONE message (no oracle).
        let instance = arguments
            .get("channel_instance")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let native = arguments
            .get("native_identity")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if !declared_identity_ok(native) {
            user_bail!(GENERIC_REFUSAL);
        }
        if !matches!(
            kubeclaw_store::channel_verification(&self.pool, instance).await,
            Ok(Verification::None | Verification::AdapterAttested)
        ) {
            user_bail!(GENERIC_REFUSAL);
        }
        // Caps first: a cap refusal must not depend on link state (no oracle).
        if link_code::caps_exceeded(&self.pool, requester)
            .await?
            .is_some()
        {
            user_bail!(TOO_MANY_MESSAGE);
        }
        // (4) Already linked (other than the requester's own flagged row): the same generic refusal.
        match kubeclaw_store::identity::get_row(&self.pool, &format!("channel:{instance}"), native)
            .await?
        {
            Some(row) if !(row.needs_relink && row.user_id == requester) => {
                user_bail!(GENERIC_REFUSAL)
            }
            _ => {}
        }
        // (5) Issue.
        let code = match link_code::issue(
            &self.pool,
            instance,
            native,
            requester,
            &ctx.channel_instance,
        )
        .await?
        {
            Ok(c) => c,
            Err(IssueError::TooManyLive | IssueError::RateLimited) => {
                user_bail!(TOO_MANY_MESSAGE)
            }
        };
        // (6) Audit (never the code) and reply.
        audit(
            &self.pool,
            Some(requester),
            "allow",
            &format!(
                "code_issued;instance={instance};target_hash={}",
                link_code::target_hash8(native)
            ),
            &via,
        )
        .await;
        Ok(serde_json::json!({
            "code": link_code::display_code(&code),
            "channel_instance": instance,
            "native_identity": native,
            "expires_in_seconds": link_code::CODE_TTL_SECS,
            "instructions": "Send this code as a direct message from the device. Do not share it."
        }))
    }
}

pub(crate) enum AttemptKind {
    Code(String),
    Yes,
}

/// Everything a redemption step needs from the Inbound. The message text is NOT copied (beyond the normalised code itself, which is hashed
/// immediately and never logged or stored).
pub(crate) struct LinkAttempt {
    pub kind: AttemptKind,
    pub native_identity: String,
    pub fingerprint: String,
    pub direct: bool,
    pub conversation_ref: String,
    pub idem: Option<String>,
}

impl LinkAttempt {
    pub(crate) fn code(
        code: String,
        inbound: &Inbound,
        direct: bool,
        idem: Option<String>,
    ) -> Self {
        Self::build(AttemptKind::Code(code), inbound, direct, idem)
    }
    pub(crate) fn yes(inbound: &Inbound, direct: bool, idem: Option<String>) -> Self {
        Self::build(AttemptKind::Yes, inbound, direct, idem)
    }
    fn build(kind: AttemptKind, inbound: &Inbound, direct: bool, idem: Option<String>) -> Self {
        LinkAttempt {
            kind,
            native_identity: inbound.native_identity.clone(),
            fingerprint: inbound.attested_fingerprint.clone(),
            direct,
            conversation_ref: inbound.conversation_ref.clone(),
            idem,
        }
    }
}

pub(crate) enum LinkReply {
    Silent,
    Ack(String),
    Error {
        code: &'static str,
        message: &'static str,
    },
}

fn refused() -> LinkReply {
    LinkReply::Error {
        code: crate::channel::LINK_CODE_REFUSED_CODE,
        message: LINK_CODE_REFUSED_MESSAGE,
    }
}

/// `user.status = 'active' AND kind = 'human'` and `identity:link` allowed with NO channel (the attested channel's own ceiling is empty
/// by default and would always deny; the calling channel's ceiling was applied at request time). Fails closed.
async fn requester_eligible(deps: &TurnDeps, requester: Uuid) -> bool {
    let active: Result<bool, _> = sqlx::query_scalar(
        r#"SELECT EXISTS(SELECT 1 FROM "user" WHERE id = $1 AND status = 'active' AND kind = 'human')"#,
    )
    .bind(requester)
    .fetch_one(&deps.pool)
    .await;
    if !matches!(active, Ok(true)) {
        return false;
    }
    matches!(
        deps.policy
            .authorize(&AuthzRequest {
                principal: PrincipalId(requester),
                verb: Verb::Invoke,
                resource: ResourceRef(IDENTITY_LINK_RESOURCE.to_string()),
                channel: None,
                via: None,
                rationale: None,
                agent_run: None,
            })
            .await,
        Ok(Decision::Allow)
    )
}

/// Audits a lapsed consent once per code (the code is burned by `take_lapsed`; a redelivered or concurrent YES finds nothing).
async fn lapse(
    pool: &PgPool,
    instance_id: &str,
    native: &str,
    conv: &str,
    reason: &str,
    via: &str,
) {
    match link_code::take_lapsed(pool, instance_id, native, conv).await {
        Ok(Some(req)) => audit(pool, Some(req), "deny", reason, via).await,
        Ok(None) => {}
        Err(e) => tracing::error!(error = %e, "recording a lapsed link code failed"),
    }
}

/// Audits `consent_lapsed` (requester principal) once for every code whose consent window lapsed with no YES. Run by the pruner.
pub async fn sweep_lapsed(pool: &PgPool) -> anyhow::Result<usize> {
    let lapsed = link_code::take_all_lapsed(pool).await?;
    for (req, instance) in &lapsed {
        audit(
            pool,
            Some(*req),
            "deny",
            &format!("consent_lapsed;instance={instance}"),
            &via(instance),
        )
        .await;
    }
    Ok(lapsed.len())
}

pub(crate) async fn handle_attempt(
    deps: &TurnDeps,
    instance_id: &str,
    attempt: &LinkAttempt,
) -> LinkReply {
    match run_attempt(deps, instance_id, attempt).await {
        Ok(r) => r,
        Err(e) => {
            tracing::error!(error = %e, instance_id = %instance_id, "link-code handling failed");
            refused()
        }
    }
}

async fn run_attempt(
    deps: &TurnDeps,
    instance_id: &str,
    attempt: &LinkAttempt,
) -> anyhow::Result<LinkReply> {
    let pool = &deps.pool;
    let via = via(instance_id);
    let native = attempt.native_identity.as_str();
    match &attempt.kind {
        AttemptKind::Code(c) => {
            let hash = link_code::code_hash(instance_id, native, c);
            // Nothing live matches: no reply, no state change (no oracle).
            // A DB error here is infrastructure, not a verdict on the message: stay silent (and log) rather than
            // answer an arbitrary code-shaped message.
            let peeked = match link_code::peek_requester(pool, instance_id, native, &hash).await {
                Ok(p) => p,
                Err(e) => {
                    tracing::error!(error = %e, instance_id = %instance_id, "link-code peek failed");
                    return Ok(LinkReply::Silent);
                }
            };
            let Some(req) = peeked else {
                return Ok(LinkReply::Silent);
            };
            let eligible = requester_eligible(deps, req).await;
            let step = link_code::start_redemption(
                pool,
                instance_id,
                native,
                &hash,
                &attempt.conversation_ref,
                attempt.direct,
                eligible,
            )
            .await?;
            Ok(match step {
                Step1::NoMatch => LinkReply::Silent,
                Step1::BurnedNotDirect(req) => {
                    audit(pool, Some(req), "deny", "burned;reason=group", &via).await;
                    LinkReply::Error {
                        code: crate::channel::LINK_CODE_BURNED_CODE,
                        message: LINK_CODE_BURNED_MESSAGE,
                    }
                }
                Step1::Refused(req, RefuseReason::AlreadyLinked) => {
                    audit(
                        pool,
                        Some(req),
                        "deny",
                        "burned;reason=already_linked",
                        &via,
                    )
                    .await;
                    refused()
                }
                Step1::Refused(req, RefuseReason::RequesterIneligible) => {
                    audit(
                        pool,
                        Some(req),
                        "deny",
                        &format!("redemption_refused;instance={instance_id}"),
                        &via,
                    )
                    .await;
                    refused()
                }
                Step1::Prompt(req) => {
                    audit(
                        pool,
                        Some(req),
                        "allow",
                        &format!(
                            "consent_prompted;instance={instance_id};target_hash={}",
                            link_code::target_hash8(native)
                        ),
                        &via,
                    )
                    .await;
                    let username: String =
                        sqlx::query_scalar(r#"SELECT username FROM "user" WHERE id = $1"#)
                            .bind(req)
                            .fetch_one(pool)
                            .await?;
                    LinkReply::Ack(consent_prompt(&username))
                }
            })
        }
        AttemptKind::Yes => {
            // Defence in depth (spec section 8): step 2 is a DIRECT conversation only. The stored conversation_ref
            // already came from a DIRECT step 1; a non-DIRECT YES is ordinary text to nobody, so say nothing.
            if !attempt.direct {
                return Ok(LinkReply::Silent);
            }
            let lapsed = format!("consent_lapsed;instance={instance_id}");
            let Some(req) =
                link_code::pending_requester(pool, instance_id, native, &attempt.conversation_ref)
                    .await?
            else {
                lapse(
                    pool,
                    instance_id,
                    native,
                    &attempt.conversation_ref,
                    &lapsed,
                    &via,
                )
                .await;
                return Ok(LinkReply::Silent);
            };
            if !requester_eligible(deps, req).await {
                link_code::burn_pending(pool, instance_id, native, &attempt.conversation_ref)
                    .await?;
                audit(
                    pool,
                    Some(req),
                    "deny",
                    &format!("redemption_refused;instance={instance_id}"),
                    &via,
                )
                .await;
                return Ok(refused());
            }
            let fp = (!attempt.fingerprint.is_empty()).then_some(attempt.fingerprint.as_str());
            Ok(
                match link_code::confirm(pool, instance_id, native, &attempt.conversation_ref, fp)
                    .await?
                {
                    Step2::Linked { requester, refresh } => {
                        audit(
                            pool,
                            Some(requester),
                            "allow",
                            &format!(
                                "redeemed;instance={instance_id};fingerprint={};refresh={}",
                                if fp.is_some() { "pinned" } else { "none" },
                                u8::from(refresh)
                            ),
                            &via,
                        )
                        .await;
                        if refresh {
                            audit_on(
                                pool,
                                "identity:key",
                                Some(requester),
                                "allow",
                                &format!("needs_relink_cleared;via=code;instance={instance_id}"),
                                &via,
                            )
                            .await;
                        }
                        LinkReply::Ack(LINKED_TEXT.to_string())
                    }
                    Step2::NoPending => {
                        lapse(
                            pool,
                            instance_id,
                            native,
                            &attempt.conversation_ref,
                            &lapsed,
                            &via,
                        )
                        .await;
                        LinkReply::Silent
                    }
                    Step2::Refused(req) => {
                        audit(
                            pool,
                            Some(req),
                            "deny",
                            &format!("redemption_refused;instance={instance_id}"),
                            &via,
                        )
                        .await;
                        refused()
                    }
                },
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct NullSink;
    #[async_trait::async_trait]
    impl crate::turn::OutboundSink for NullSink {
        fn bind_turn(&self, _t: &str, _i: &str) {}
        async fn send_start(&self, _t: &str, _c: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn send_chunk(&self, _t: &str, _d: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn send_end(
            &self,
            _t: &str,
            _text: &str,
            _error: Option<String>,
            _rich: crate::turn::OutboundRich,
        ) -> anyhow::Result<crate::RouteOutcome> {
            Ok(crate::RouteOutcome::Delivered)
        }
    }

    fn test_turn_deps(pool: &sqlx::PgPool) -> TurnDeps {
        use std::collections::HashMap;
        use std::sync::Arc;
        TurnDeps {
            services: Default::default(),
            background: Arc::new(crate::task::background::BackgroundJobs::new(
                crate::config::BackgroundConfig::default(),
            )),
            pool: pool.clone(),
            policy: Arc::new(kubeclaw_policy::SqlPolicyEngine::new(pool.clone())),
            llm: Arc::new(crate::llm::FakeLlm::scripted(vec![])),
            jobs: Arc::new(crate::jobs::FakeJobRunner::new(HashMap::new())),
            outbound: Arc::new(NullSink),
            builtins: vec![],
            capabilities: Arc::new(crate::capability::FakeCapability::new(
                vec![],
                HashMap::new(),
            )),
            keyring: None,
            capability_token_ttl: std::time::Duration::from_secs(60),
            identity_token_max_bytes: crate::principal_claims::DEFAULT_IDENTITY_TOKEN_MAX_BYTES,
            model: "m".into(),
            context_window_tokens: 200_000,
            max_output_tokens: 4096,
            thinking_budget: None,
            large_attachment_max_bytes: 5_242_880,
            pending_attachments: Default::default(),
            default_system_prompt: None,
            live_turns: Default::default(),
            turn_control: Default::default(),
            oidc: None,
            admin_oidc_audience: None,
            matrix: None,
            signed_webhook: None,
            health: crate::capability::health::CapabilityHealth::disabled(),
        }
    }

    /// R11: a pending human is not an eligible link requester; an active, granted human is (control).
    #[tokio::test]
    async fn a_pending_user_is_not_an_eligible_link_requester() {
        use kubeclaw_test_support::fixtures::{grant_role, insert_user};
        let (pool, _g) = kubeclaw_test_support::fresh_db().await;
        let deps = test_turn_deps(&pool);
        let active = insert_user(&pool, "link-a", None, "active").await;
        let pending = insert_user(&pool, "link-p", None, "pending").await;
        for u in [active, pending] {
            grant_role(&pool, "user", &u.to_string(), IDENTITY_LINK_RESOURCE).await;
        }
        assert!(requester_eligible(&deps, active).await, "control: active + granted");
        assert!(
            !requester_eligible(&deps, pending).await,
            "pending is refused even with the grant"
        );
    }

    #[test]
    fn the_shape_matcher_intercepts_codes_and_nothing_else() {
        assert_eq!(
            shape_matches("LINK-7K3M-9Q2V-X8TD").as_deref(),
            Some("7K3M9Q2VX8TD")
        );
        assert_eq!(
            shape_matches("  link-7k3m-9q2v-x8td ").as_deref(),
            Some("7K3M9Q2VX8TD")
        );
        for ordinary in [
            "hello",
            "what is the weather in paris",
            "7K3M9Q2VX8T",
            "my order number is 1234567890123",
            "YES",
            "",
            "Transmission",
            "presentation",
            "123456789012",
            "LINK 1234",
            "please send LINK-7K3M-9Q2V-X8TD to the bot",
        ] {
            assert_eq!(
                shape_matches(ordinary),
                None,
                "{ordinary:?} must reach the model"
            );
        }
        assert!(
            shape_matches(&"A".repeat(10_000)).is_none(),
            "an enormous message is not scanned past the bound"
        );
    }

    #[test]
    fn only_an_exact_yes_is_an_affirmation() {
        for y in ["YES", "yes", " Yes \n"] {
            assert!(is_affirmation(y), "{y:?}");
        }
        for n in ["yes please", "y", "no", "yes!", "", "YES YES"] {
            assert!(!is_affirmation(n), "{n:?}");
        }
    }

    #[test]
    fn reply_texts_never_contain_a_code_or_the_declared_identity() {
        for t in [
            CONSENT_PROMPT_TEMPLATE,
            LINKED_TEXT,
            LINK_CODE_REFUSED_MESSAGE,
            LINK_CODE_BURNED_MESSAGE,
        ] {
            assert!(!t.contains("LINK-"), "{t}");
        }
        assert_eq!(
            consent_prompt("alice"),
            "This will link this device to account alice. Reply YES within 2 minutes to confirm."
        );
    }

    #[test]
    fn a_declared_identity_is_validated() {
        assert!(declared_identity_ok("0b1c2d3e-0000-4000-8000-00000000000a"));
        for bad in ["", "channel:dev/x", "a\nb", "a\0b", &"a".repeat(257)] {
            assert!(!declared_identity_ok(bad), "{bad:?}");
        }
        assert!(declared_identity_ok(&"a".repeat(256)));
    }
}
