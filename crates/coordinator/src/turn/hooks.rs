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
use kubeclaw_store::capability::load_all_capability_manifests;

/// Ceiling on bytes the coordinator will inline into an MCP call. Distinct
/// from `Features.max_message_bytes`, which caps a channel's INBOUND wire
/// message and says nothing about outbound inlining.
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
    for row in rows {
        if !row.hooks.iter().any(|h| h == kind.reserved_name()) {
            continue;
        }
        // Hooks are hidden from the model but NOT outside RBAC: a
        // capability the principal cannot reach must not have its hooks
        // run, even though the model never sees them run.
        if !authorize_capability(deps.policy.as_ref(), ctx, &row.name).await? {
            continue;
        }

        let outcome: anyhow::Result<serde_json::Value> = async {
            if payload_bytes > MAX_INLINE_CONTENT_BYTES {
                anyhow::bail!(
                    "payload of {payload_bytes} bytes is too large to inline \
                     (ceiling {MAX_INLINE_CONTENT_BYTES} bytes)"
                );
            }

            // Identity per call, from the pinned `TurnContext` -- never
            // from arguments -- and audience-bound to this one capability.
            let token = keyring.mint_identity(
                &ctx.principal.0.to_string(),
                &ctx.channel_instance,
                &ctx.conversation_ref,
                &row.name,
                deps.capability_token_ttl,
            )?;

            let call = deps
                .capabilities
                .call_tool(&row.endpoint, &token, kind.reserved_name(), payload.clone())
                .await?;
            if call.is_error {
                anyhow::bail!("capability returned isError: true");
            }
            Ok(call.content)
        }
        .await;

        match outcome {
            Ok(content) => injected.push(content),
            Err(e) => {
                // Named error, not a nested `anyhow` context: `anyhow::Error`'s
                // `Display` shows only the outermost message, so the specific
                // failure (ceiling, transport, isError) is folded into this
                // one message rather than a cause `to_string()` would drop.
                let err = anyhow::anyhow!(
                    "hook {} on capability '{}' failed: {e}",
                    kind.reserved_name(),
                    row.name
                );
                if kind.fails_closed() {
                    return Err(err);
                }
                tracing::warn!(error = %err, "fail-open hook failed; continuing without its contribution");
            }
        }
    }

    Ok(injected)
}
