use super::*;

/// The ONLY production entry to `prepare`: re-checks the credential that admitted the session (before quota, hooks or any write,
/// in both coordinator modes; fail closed), runs PREPARE, then wipes the live Inbound if it was a consumed `/secret` command.
pub(super) async fn prepare_admit(deps: &TurnDeps, instance_id: &str, verified_hash: &str, inbound: &mut Inbound) -> Admit {
    if let Some(refusal) = credential_refusal(deps, instance_id, verified_hash).await {
        return refusal;
    }
    let admit = prepare(deps, instance_id, inbound).await;
    scrub_if_secret(&admit, inbound);
    admit
}

/// `Some(refusal)` unless the session's verified hash is still the stored one. A database error is logged apart from "rotated".
async fn credential_refusal(deps: &TurnDeps, instance_id: &str, verified_hash: &str) -> Option<Admit> {
    let recheck = auth::verified_hash_still_current(&deps.pool, instance_id, verified_hash).await;
    match recheck {
        Ok(true) => return None,
        Ok(false) => tracing::warn!(
            instance_id = %instance_id,
            "refusing an inbound: the channel credential that admitted its session is no longer current"
        ),
        Err(e) => tracing::error!(
            error = %e,
            instance_id = %instance_id,
            "credential re-check at admission failed; failing closed"
        ),
    }
    Some(Admit::refuse(SESSION_REVOKED_CODE, SESSION_REVOKED_MESSAGE))
}

fn unsupported_control(instance_id: &str, raw: i32) -> Admit {
    // debug, not warn: any adapter (or user it relays for) can send arbitrary values, so this
    // must not be a log-flooding lever; the refusal itself is the visible signal.
    tracing::debug!(
        instance_id = %instance_id, control = raw,
        "refusing an inbound with an unsupported control value"
    );
    Admit::refuse(UNSUPPORTED_CONTROL_CODE, UNSUPPORTED_CONTROL_MESSAGE)
}
async fn prepare(deps: &TurnDeps, instance_id: &str, inbound: &Inbound) -> Admit {
    // Spec D7: a value we do not know is refused BEFORE any verification or lookup (fail
    // closed); it is never treated as NONE.
    let control = match Control::try_from(inbound.control) {
        Err(_) => {
            return unsupported_control(instance_id, inbound.control)
        }
        Ok(c) => c,
    };
    if let Some(refusal) = limit_refusal(inbound, control) {
        return refusal;
    }
    let verification = match kubeclaw_store::channel_verification(&deps.pool, instance_id).await {
        Ok(v) => v,
        Err(e) => {
            // Fail closed: if we cannot determine this channel's verification scheme we
            // must not assume it is `none`.
            tracing::error!(
                error = %e,
                instance_id = %instance_id,
                "could not determine this channel's verification scheme; \
                 refusing the turn rather than assuming it does not require one"
            );
            return Admit::refuse(IDENTITY_UNAVAILABLE_CODE, IDENTITY_UNAVAILABLE_MESSAGE);
        }
    };
    if let Err(m) = check_native_identity(verification, &inbound.native_identity) {
        return Admit::refuse(INVALID_NATIVE_IDENTITY_CODE, &m);
    }
    // Spec D8, S3: for the schemes that still refuse (matrix_event, signed_webhook) this is decided from the scheme alone,
    // before any verifier call or lookup of turns, so the refusal is identical for every caller and cannot probe turns.
    if control == Control::Cancel && !cancel_covered(verification) {
        return Admit::refuse(CANCEL_NOT_SUPPORTED_CODE, CANCEL_NOT_SUPPORTED_MESSAGE);
    }
    // Same shape as the CANCEL refusal above: decided from the scheme alone, before any verifier call.
    if matches!(control, Control::Approve | Control::Deny) && !approval_control_covered(verification) {
        return Admit::refuse(APPROVAL_CONTROL_NOT_SUPPORTED_CODE, APPROVAL_CONTROL_NOT_SUPPORTED_MESSAGE);
    }
    let mut verified = match verify_inbound(deps, instance_id, verification, inbound).await {
        Ok(v) => v,
        Err(e) => return Admit::refuse(e.code(), e.message()),
    };
    // Issue #71: never the token, signed payload, native identity or conversation_ref.
    tracing::debug!(
        instance_id = %instance_id,
        scheme = ?verification,
        principal_id = %verified.principal.0,
        "inbound verified"
    );
    // D8/D10: the owner fast path, BEFORE record_seen, LINK/YES, `/secret`, dm_only and any Redact. Skipped for CANCEL (D11: a
    // stranger's cancel stays "nothing to cancel" via the non-creating `cancel_for_owner` lookup). A refused message is not recorded
    // as seen and is never intercepted, so nothing of it is stored or redacted. `run_accepted` re-decides authoritatively.
    if control != Control::Cancel {
        match kubeclaw_store::conversation::conversation_owner(
            &deps.pool,
            instance_id,
            &inbound.conversation_ref,
        )
        .await
        {
            Ok(Some(o)) if o != verified.principal.0 => {
                return Admit::refuse(CONVERSATION_NOT_OWNED_CODE, CONVERSATION_NOT_OWNED_MESSAGE);
            }
            Ok(_) => {}
            Err(e) => {
                tracing::error!(error = %e, instance_id = %instance_id, "owner check failed");
                return Admit::refuse(IDENTITY_UNAVAILABLE_CODE, IDENTITY_UNAVAILABLE_MESSAGE);
            }
        }
    }
    let owner = Owner::new(verified.principal, &inbound.native_identity);
    let idem = match dedupe_key(
        verification,
        inbound,
        verified.principal,
        verified.signed_webhook.as_ref(),
    ) {
        Ok(k) => k,
        Err(e) => {
            tracing::error!(error = %e, instance_id = %instance_id, "computing the inbound dedupe key failed");
            return Admit::refuse(IDENTITY_UNAVAILABLE_CODE, IDENTITY_UNAVAILABLE_MESSAGE);
        }
    };
    // Spec section 8: on a weak channel a whole-message `LINK-XXXX-XXXX-XXXX` (or a YES while a consent prompt is pending for this sender
    // in this conversation) is intercepted BEFORE any gate or the model. After verify/idem so a signed_payload is still refused and the
    // dedupe key exists. The text is never copied into an `Accepted`.
    if verified.weak && control == Control::None {
        let direct = device::conversation_is_direct(inbound.conversation_kind);
        if let Some(code) = crate::identity_link::shape_matches(&inbound.text) {
            return Admit::LinkCode(crate::identity_link::LinkAttempt::code(
                code,
                inbound,
                direct,
                idem.clone(),
            ));
        }
        if crate::identity_link::is_affirmation(&inbound.text)
            && kubeclaw_store::link_code::pending_requester(
                &deps.pool,
                instance_id,
                &inbound.native_identity,
                &inbound.conversation_ref,
            )
            .await
            .ok()
            .flatten()
            .is_some()
        {
            return Admit::LinkCode(crate::identity_link::LinkAttempt::yes(
                inbound,
                direct,
                idem.clone(),
            ));
        }
    }
    // Spec 5.2: a message whose first word is `/secret` is consumed alongside the LINK path, BEFORE dm_only, the gates, the queue and
    // the model. Decided on the EFFECTIVE text: for signed_webhook that is the verified body's text, never the adapter's `Inbound.text`.
    if control == Control::None {
        let effective: &str = verified
            .signed_webhook
            .as_ref()
            .map_or(inbound.text.as_str(), |c| c.text.as_str());
        if let Some(command) = crate::secrets::chat::parse_secret_command(effective) {
            // The value now lives only in the command's `Zeroizing`; wipe the verified text clone that carried it.
            if let Some(ctx) = verified.signed_webhook.as_mut() {
                zeroize::Zeroize::zeroize(&mut ctx.text);
            }
            return Admit::Secret(crate::secrets::chat::SecretAttempt::new(
                command,
                verified.principal,
                device::conversation_is_direct(inbound.conversation_kind),
                verified.weak,
                inbound, idem.clone(),
            ));
        }
    }
    // Data governance 8.1: `/forget-me` (every scheme) and, while a pending row exists for this conversation, `ERASE ME` (direct only) are
    // consumed on the effective text BEFORE `/approve` and the model; the text is never copied into the Admit.
    if control == Control::None {
        let effective: &str = verified
            .signed_webhook
            .as_ref()
            .map_or(inbound.text.as_str(), |c| c.text.as_str());
        let direct = device::conversation_is_direct(inbound.conversation_kind);
        let attempt = || crate::self_erase::SelfEraseAttempt::new(verified.principal, verified.weak_sender.clone(), verified.weak, direct, idem.clone());
        // Direct conversations only (spec 8.1, errata E2): in a group neither text is a command, it is an ordinary message.
        let request_shape = direct && crate::self_erase::parse_request(effective);
        let confirm_shape = direct && crate::self_erase::is_confirmation(effective);
        if request_shape || confirm_shape {
            // A disabled (or erased) user is not intercepted: the message takes the ordinary path and is refused like any other of theirs.
            // A failed lookup is NOT "not active" (errata E2): the command never falls through to the model on a database error.
            let active = kubeclaw_store::rbac::user_active_status(&deps.pool, &verified.principal.0.to_string()).await;
            let may_intercept = match &active {
                Ok(Some(true)) | Err(_) => true,
                Ok(_) => false,
            };
            if may_intercept {
                if request_shape {
                    // On an error the handler's own eligibility reads decide, and map a database failure to identity_unavailable.
                    return Admit::SelfEraseRequest(attempt());
                }
                match kubeclaw_store::self_erase::pending(
                    &deps.pool,
                    verified.principal.0,
                    instance_id,
                    &inbound.conversation_ref,
                )
                .await
                {
                    Ok(true) => return Admit::SelfEraseConfirm(attempt()),
                    Ok(false) => {}
                    Err(e) => {
                        tracing::error!(error = %e, "reading the self-erase pending row failed");
                        return Admit::refuse(IDENTITY_UNAVAILABLE_CODE, IDENTITY_UNAVAILABLE_MESSAGE);
                    }
                }
                if let Err(e) = &active {
                    tracing::error!(error = %e, "reading the user's status for a self-erase confirmation failed");
                }
            }
        }
        // Capability notices 4.2: `/notices` is consumed on the same effective text, after `/forget-me` and before `/approve` and the model.
        if let Some(a) = crate::capability_notice::intercept(deps, effective, verified.principal, verified.weak_sender.clone(), verified.weak, idem.clone(), crate::capability_notice::ConversationFacts { direct, claim: may_claim(verification, inbound.conversation_kind), kind: inbound.conversation_kind }).await {
            return Admit::Notices(a);
        }
    }
    // Spec 3.5/4.5: `/approve` and `/deny` on the same effective text as `/secret`; not DM-only (the owner match binds it).
    if control == Control::None {
        let effective: &str = verified
            .signed_webhook
            .as_ref()
            .map_or(inbound.text.as_str(), |c| c.text.as_str());
        if let Some(command) = crate::turn::approval::parse_command(effective) {
            let owner = approval_owner(&verified, inbound);
            return Admit::Approval { command, owner, idem };
        }
    }
    // Spec 4.4: an approval control goes through the conversation-owner check above (unlike CANCEL), is not DM-only (the owner and
    // digest bind it, as for `/approve`) and is deduplicated on a non-empty key.
    if matches!(control, Control::Approve | Control::Deny) {
        let owner = approval_owner(&verified, inbound);
        let decision = if control == Control::Approve {
            crate::turn::approval::Decision::Approve
        } else {
            crate::turn::approval::Decision::Deny
        };
        return Admit::ApprovalControl {
            approval_id: inbound.approval_id.clone(),
            arguments_sha256: inbound.arguments_sha256.clone(),
            decision,
            owner,
            idem,
        };
    }
    let group_policy = if verification == kubeclaw_store::Verification::AdapterAttested
        && !device::conversation_is_direct(inbound.conversation_kind)
    {
        match kubeclaw_store::channel_group_policy(&deps.pool, instance_id).await {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!(instance_id = %instance_id, error = %e, "reading the group policy failed; using dm_only (fail closed)");
                kubeclaw_store::GroupPolicy::DmOnly
            }
        }
    } else {
        kubeclaw_store::GroupPolicy::DmOnly
    };
    if refuse_for_group_policy(verification, group_policy, inbound.conversation_kind) {
        return Admit::refuse(GROUP_TOOLS_DISABLED_CODE, GROUP_TOOLS_DISABLED_MESSAGE);
    }
    if control == Control::Cancel {
        // `text` and `attachments` are ignored on a CANCEL. A NON-EMPTY idempotency key is
        // deduplicated like any Inbound (an adapter's at-least-once replay of a delivered cancel
        // must not cancel the owner's NEXT turn); an empty key is not (spec §14 C2).
        return Admit::Cancel { owner, idem };
    }
    // V7: for signed_webhook the text is always the VERIFIED body's `text_pointer`
    // value; every other scheme keeps the adapter's claim.
    let text = verified
        .signed_webhook
        .as_ref()
        .map(|c| c.text.clone())
        .unwrap_or_else(|| inbound.text.clone());
    Admit::Message(Accepted {
        owner,
        principal: verified.principal,
        idem,
        text,
        attachments: inbound.attachments.clone(),
        weak_sender: verified.weak_sender,
        direct: origin_for_conversation_kind(inbound.conversation_kind).direct,
        native_identity: inbound.native_identity.clone(),
        conversation_kind: inbound.conversation_kind,
        native_message_id: inbound.native_message_id.clone(),
        claim: may_claim(verification, inbound.conversation_kind),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turn::{OutboundRich, OutboundSink};
    use kubeclaw_proto::channel::ConversationKind;
    use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
    use std::collections::HashMap;
    use std::sync::Arc;

    /// The hash every test session "proved"; `set_credential` stores it so the admission re-check passes.
    const HASH: &str = "0000000000000000000000000000000000000000000000000000000000000001";

    async fn set_credential(pool: &sqlx::PgPool) {
        sqlx::query("UPDATE channel_instance SET credential_ref = $1 WHERE id = 'chan'")
            .bind(HASH)
            .execute(pool)
            .await
            .unwrap();
    }

    struct NullSink;
    #[async_trait::async_trait]
    impl OutboundSink for NullSink {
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
            _rich: OutboundRich,
        ) -> anyhow::Result<crate::RouteOutcome> {
            Ok(crate::RouteOutcome::Delivered)
        }
    }

    fn deps(pool: &sqlx::PgPool) -> TurnDeps {
        TurnDeps {
            services: Default::default(),
            usage: Default::default(),
            egress_tag_grace: Default::default(),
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
            reserved_oidc_issuers: Vec::new(),
            matrix: None,
            signed_webhook: None,
            health: crate::capability::health::CapabilityHealth::disabled(),
        }
    }

    fn inbound(text: &str) -> Inbound {
        Inbound {
            conversation_ref: "c1".into(),
            native_identity: "alice-native".into(),
            text: text.into(),
            idempotency_key: "k1".into(),
            conversation_kind: ConversationKind::Direct as i32,
            ..Default::default()
        }
    }

    /// The call site `handle_inbound_body` uses: removing the scrub from `prepare_admit` fails this test.
    #[tokio::test]
    async fn prepare_admit_wipes_the_live_inbound_for_a_secret_and_leaves_a_message_alone() {
        let (pool, _g) = kubeclaw_test_support::fresh_db().await;
        insert_channel(&pool, "chan", "none").await;
        set_credential(&pool).await;
        let alice = insert_user(&pool, "alice", None, "active").await;
        sqlx::query("INSERT INTO identity (provider, subject, user_id) VALUES ('channel:chan', 'alice-native', $1)")
            .bind(alice)
            .execute(&pool)
            .await
            .unwrap();
        let d = deps(&pool);

        let mut secret = inbound("/secret acme sk-live-9");
        let admit = prepare_admit(&d, "chan", HASH, &mut secret).await;
        assert!(
            matches!(admit, Admit::Secret(_)),
            "control: it was intercepted"
        );
        assert!(secret.text.is_empty(), "the live text was wiped");

        let mut ordinary = inbound("hello there");
        let admit = prepare_admit(&d, "chan", HASH, &mut ordinary).await;
        assert!(!matches!(admit, Admit::Secret(_)));
        assert_eq!(
            ordinary.text, "hello there",
            "an ordinary message is untouched"
        );
    }

    /// The attempt carries the instance's weakness, read by the handler's channel gate.
    #[tokio::test]
    async fn a_weak_instance_marks_the_attempt_weak_and_a_verified_one_does_not() {
        for scheme in ["none", "adapter_attested"] {
            let (pool, _g) = kubeclaw_test_support::fresh_db().await;
            insert_channel(&pool, "chan", scheme).await;
            set_credential(&pool).await;
            let alice = insert_user(&pool, "alice", None, "active").await;
            sqlx::query("INSERT INTO identity (provider, subject, user_id) VALUES ('channel:chan', 'alice-native', $1)")
                .bind(alice)
                .execute(&pool)
                .await
                .unwrap();
            let mut i = inbound("/secret acme");
            match prepare_admit(&deps(&pool), "chan", HASH, &mut i).await {
                Admit::Secret(a) => assert!(a.weak(), "{scheme} is weak"),
                _ => panic!("{scheme}: the message must be intercepted"),
            }
        }
    }

    /// The owner check precedes `/secret` interception: a non-owner's `/secret` is refused, never `Admit::Secret`.
    #[tokio::test]
    async fn a_non_owners_secret_is_refused_not_intercepted_and_the_owners_is() {
        let (pool, _g) = kubeclaw_test_support::fresh_db().await;
        insert_channel(&pool, "chan", "none").await;
        set_credential(&pool).await;
        let alice = insert_user(&pool, "alice", None, "active").await;
        let bob = insert_user(&pool, "bob", None, "active").await;
        sqlx::query("INSERT INTO identity (provider, subject, user_id) VALUES ('channel:chan', 'alice-native', $1)")
            .bind(alice)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO conversation (channel_instance_id, conversation_ref, owner_principal) VALUES ('chan', 'c1', $1)")
            .bind(bob)
            .execute(&pool)
            .await
            .unwrap();
        let d = deps(&pool);
        let mut theirs = inbound("/secret acme sk-live-9");
        match prepare_admit(&d, "chan", HASH, &mut theirs).await {
            Admit::Refuse { code, .. } => assert_eq!(code, super::CONVERSATION_NOT_OWNED_CODE),
            _ => panic!("a non-owner's /secret must be refused before interception"),
        }
        sqlx::query("UPDATE conversation SET owner_principal = $1")
            .bind(alice)
            .execute(&pool)
            .await
            .unwrap();
        let mut mine = inbound("/secret acme sk-live-9");
        assert!(
            matches!(prepare_admit(&d, "chan", HASH, &mut mine).await, Admit::Secret(_)),
            "control: the owner's /secret is intercepted"
        );
    }
}
