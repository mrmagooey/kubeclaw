//! Hooks at turn-loop steps 7 and 10 (architecture spec §6.3): reserved
//! `kubeclaw/`-prefixed MCP tools a capability may declare in
//! `capability_manifest.hooks[]`, called by the coordinator at fixed points
//! in a turn and hidden from the model (`tools::visible_capability_tools`
//! filters every `kubeclaw/`-prefixed name out of the model-visible list;
//! this module is the only caller of those same names).
//!
//! `on_error` is fixed per hook KIND, never per capability -- `hooks[]` is a
//! flat array of reserved names with nowhere to carry a per-capability
//! override. The asymmetry is deliberate (architecture §6.3): `on_attachment`
//! *transforms* content (e.g. audio -> transcription), so a broken one fails
//! the turn -- "an agent silently receiving an empty audio message is worse
//! than an error". `on_turn_pre`/`on_turn_post` are additive context, so a
//! broken one fails open -- "a RAG outage degrades the answer rather than
//! taking the system down".

use super::tools::authorize_capability;
use super::{TurnContext, TurnDeps};
use crate::capability::health::Source;
use crate::capability::CallContext;
use kubeclaw_store::capability::load_all_capability_manifests;

/// Ceiling on bytes the coordinator will inline into an MCP call. Distinct
/// from `Features.max_message_bytes`, which caps a channel's INBOUND wire
/// message and says nothing about outbound inlining.
/// Ceiling on a whole hook phase, across every capability declaring that
/// hook. Distinct from the per-request timeout inside `CapabilityClient`:
/// that bounds one call, this bounds the phase, so adding capabilities
/// cannot lengthen a turn without limit.
const HOOK_PHASE_BUDGET: std::time::Duration = std::time::Duration::from_secs(10);

pub const MAX_INLINE_CONTENT_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookKind {
    OnAttachment,
    OnTurnPre,
    OnTurnPost,
}

impl HookKind {
    pub fn reserved_name(&self) -> &'static str {
        match self {
            HookKind::OnAttachment => "kubeclaw/on_attachment",
            HookKind::OnTurnPre => "kubeclaw/on_turn_pre",
            HookKind::OnTurnPost => "kubeclaw/on_turn_post",
        }
    }

    /// The shared hook identity (both spellings live in `kubeclaw_store::hook_names`).
    pub fn hook(&self) -> kubeclaw_store::hook_names::HookKind {
        use kubeclaw_store::hook_names::HookKind as H;
        match self {
            HookKind::OnAttachment => H::OnAttachment,
            HookKind::OnTurnPre => H::OnTurnPre,
            HookKind::OnTurnPost => H::OnTurnPost,
        }
    }

    /// Fixed per kind by architecture §6.3 -- see module doc for why there
    /// is no per-capability override. `OnAttachment` is the one
    /// content-transforming hook; the other two are additive and fail
    /// open.
    pub fn fails_closed(&self) -> bool {
        matches!(self, HookKind::OnAttachment)
    }
}

/// Runs every authorized capability that declares `kind`, in
/// `capability_manifest` name order so a turn's behaviour is reproducible.
/// Returns injected content from the hooks that returned any -- `Ok(vec![])`
/// is a valid, common result (no capability declares `kind`, or every
/// fail-open one failed). `Err` only when a fail-closed hook failed.
pub async fn run_hooks(
    deps: &TurnDeps,
    ctx: &TurnContext,
    kind: HookKind,
    payload: serde_json::Value,
) -> anyhow::Result<Vec<serde_json::Value>> {
    // Same binding constraint as `tools::visible_tool_list`: no keyring
    // means this coordinator cannot mint an identity token, so no
    // capability -- and thus no hook -- is ever called anonymously.
    let Some(keyring) = deps.keyring.as_ref() else {
        return Ok(Vec::new());
    };

    let mut rows = load_all_capability_manifests(&deps.pool).await?;
    rows.sort_by(|a, b| a.name.cmp(&b.name));

    // Checked once: the payload is identical on every capability's call.
    let payload_bytes = serde_json::to_vec(&payload)
        .map_err(|e| anyhow::anyhow!("serialising hook payload: {e}"))?
        .len();

    let mut injected = Vec::new();
    // Authorize and mint FIRST, serially: both are local (a policy query and
    // an EdDSA signature), and a capability the principal cannot reach must
    // never be dialled at all. Hooks are hidden from the model but NOT
    // outside RBAC -- and because they are invisible, an authorization gap
    // here would leave no trace in anything the model or user ever sees.
    let mut to_call: Vec<(
        kubeclaw_store::capability::CapabilityRow,
        String,
        Option<String>,
        u64,          // the health epoch, read before dialling (SD5)
        &'static str, // the hook spelling this manifest declared
    )> = Vec::new();
    for row in rows {
        // The spelling this manifest declared (dotted when both are stored) is the name the capability is called with.
        let Some(declared) = kubeclaw_store::hook_names::declared_spelling(&row.hooks, kind.hook())
        else {
            continue;
        };
        if !authorize_capability(deps.policy.as_ref(), ctx, &row.name).await? {
            continue;
        }
        // A mint failure (identity OR delegation) follows the hook kind's own
        // posture: fail-closed hooks abort (as any other hook failure does),
        // fail-open hooks skip THIS row only -- one capability's bad token must
        // not abort the turn or starve healthy hooks.
        let workload = format!("hook:{}", row.name);
        let token = match crate::principal_claims::mint_workload_identity(
            crate::principal_claims::WorkloadIdentityRequest {
                pool: &deps.pool,
                keyring,
                principal: ctx.principal,
                context: crate::principal_claims::ClaimsContext::Channel(&ctx.channel_instance),
                conversation_ref: &ctx.conversation_ref,
                audience: &row.name,
                decl: row.identity_claims.as_ref(),
                ttl: deps.capability_token_ttl,
                max_bytes: deps.identity_token_max_bytes,
                workload: &workload,
            },
        )
        .await
        {
            Ok(minted) => minted.token,
            Err(e) => {
                let err = anyhow::anyhow!(
                    "hook {} on capability '{}': minting identity failed: {e}",
                    declared,
                    row.name
                );
                if kind.fails_closed() {
                    return Err(err);
                }
                tracing::warn!(error = %err, "fail-open hook skipped: identity mint failed");
                continue;
            }
        };
        let delegation = match super::delegation::turn_delegation(
            keyring,
            ctx,
            format!("capability:{}", row.name),
            &row.uses,
            crate::capability::delegation_ttl(),
        ) {
            Ok(d) => d,
            Err(e) => {
                let err = anyhow::anyhow!(
                    "hook {} on capability '{}': minting delegation failed: {e}",
                    declared,
                    row.name
                );
                if kind.fails_closed() {
                    return Err(err);
                }
                tracing::warn!(error = %err, "fail-open hook skipped: delegation mint failed");
                continue;
            }
        };
        let epoch = deps.health.epoch(&row.name);
        to_call.push((row, token, delegation, epoch, declared));
    }

    // Checked once, before any call: the payload is the same for every hook
    // of this kind, so an over-ceiling payload fails the whole phase rather
    // than being re-detected per capability.
    if payload_bytes > MAX_INLINE_CONTENT_BYTES && !to_call.is_empty() {
        let err = anyhow::anyhow!(
            "hook {} payload of {payload_bytes} bytes is too large to inline \
             (ceiling {MAX_INLINE_CONTENT_BYTES} bytes)",
            kind.reserved_name()
        );
        if kind.fails_closed() {
            return Err(err);
        }
        tracing::warn!(error = %err, "fail-open hook payload over ceiling; skipping this phase");
        return Ok(Vec::new());
    }

    // CONCURRENTLY, under one phase budget -- the same discipline
    // `visible_capability_tools` uses, and for the same reason. A serial
    // loop here adds every hook-declaring capability's latency to every
    // turn: N capabilities each allowed the per-request timeout costs N x
    // that timeout at step 7, before the LLM is reached. That is the
    // unbounded-turn-cost class of 9d1acd0 multiplied by capability count,
    // and it was fixed on the tool-listing path one task earlier; leaving
    // the sibling path serial would reintroduce it by a different door.
    let call_ctx = CallContext {
        turn_id: Some(ctx.turn_id.0.clone()),
        ..Default::default()
    };
    let calls =
        futures::future::join_all(to_call.iter().map(|(row, token, delegation, _, declared)| {
            deps.capabilities.call_tool(
                &row.endpoint,
                token,
                declared,
                payload.clone(),
                delegation.as_deref(),
                &call_ctx,
            )
        }));
    let results = match tokio::time::timeout(HOOK_PHASE_BUDGET, calls).await {
        Ok(results) => results,
        Err(_) => {
            let err = anyhow::anyhow!(
                "hook {} phase exceeded its {}s budget across {} capabilities",
                kind.reserved_name(),
                HOOK_PHASE_BUDGET.as_secs(),
                to_call.len()
            );
            if kind.fails_closed() {
                return Err(err);
            }
            tracing::warn!(error = %err, "fail-open hook phase timed out; continuing without contributions");
            return Ok(Vec::new());
        }
    };

    for ((row, _token, _delegation, epoch, declared), result) in to_call.into_iter().zip(results) {
        // Spec 9.1 site 3: an `Ok` with `is_error` is still a success signal (the server answered), although the hook
        // itself is treated as failed below.
        deps.health
            .record_outcome(&row.name, epoch, Source::Call, &result);
        let outcome = result.and_then(|call| {
            if call.is_error {
                anyhow::bail!("capability returned isError: true");
            }
            Ok(call.content)
        });
        match outcome {
            Ok(content) => injected.push(content),
            Err(e) => {
                // Named error, not a nested `anyhow` context: `anyhow::Error`'s
                // `Display` shows only the outermost message, so the specific
                // failure (transport, isError) is folded into this one message
                // rather than a cause `to_string()` would drop.
                let err =
                    anyhow::anyhow!("hook {} on capability '{}' failed: {e}", declared, row.name);
                if kind.fails_closed() {
                    return Err(err);
                }
                tracing::warn!(error = %err, "fail-open hook failed; continuing without its contribution");
            }
        }
    }

    Ok(injected)
}
