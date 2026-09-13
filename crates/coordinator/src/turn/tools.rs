//! Architecture spec §7 step 6 (visible tool list) and step 9
//! (re-authorization). Both stages share `authorize_tool` so they can never
//! disagree about what "authorized" means, and every call -- allow or deny
//! -- goes through `PolicyEngine::authorize`, which writes its own audit
//! row.

use super::TurnContext;
use kubeclaw_policy::{AuthzRequest, Decision, PolicyEngine, ResourceRef, Verb};
use kubeclaw_store::ChannelInstanceId;
use std::sync::Arc;

// `ToolManifestRow` is DEFINED IN `crate::jobs` (Task 4), not here.
//
// Both this task and Task 4 were drafted in parallel and each defined it,
// which would be a duplicate-definition compile error. It lives in `jobs`
// because `JobRunner::run(&self, tool: &ToolManifestRow, ..)` names it in
// its signature, and because the dependency direction is `turn -> jobs`:
// a lower-level module must not import from a higher-level one.
//
// This module QUERIES the registry table and constructs the type; it does
// not own it.
use crate::jobs::ToolManifestRow;

/// A coordinator built-in tool (architecture §7 step 6 amendment):
/// `kubeclaw/schedule_turn` is never a `tool_manifest` row -- that schema
/// rejects `/` in names -- but the model must still be able to see and call
/// it. This inverts the `kubeclaw/`-prefixed hook precedent (§6.3): hooks
/// are hidden from the model, built-ins are offered to it. A built-in still
/// passes the same grants-and-ceiling intersection as any registry tool.
#[async_trait::async_trait]
pub trait BuiltinTool: Send + Sync {
    fn name(&self) -> &'static str;
    fn description(&self) -> &'static str;
    fn input_schema(&self) -> serde_json::Value;
    async fn call(
        &self,
        ctx: &TurnContext,
        arguments: serde_json::Value,
    ) -> anyhow::Result<serde_json::Value>;
}

pub enum ToolSource {
    Registry(ToolManifestRow),
    Builtin(Arc<dyn BuiltinTool>),
}

pub struct VisibleTool {
    pub name: String,
    pub description: String,
    pub input_schema: serde_json::Value,
    pub source: ToolSource,
}

/// The one authorization check for tool visibility and tool invocation. It
/// is deliberately the *same* function at step 6 (build the visible list)
/// and step 9 (re-authorize before running) so the two can never disagree
/// about what "authorized" means, and every call -- allow or deny -- goes
/// through `PolicyEngine::authorize`, which writes its own audit row.
pub async fn authorize_tool(
    policy: &dyn PolicyEngine,
    ctx: &TurnContext,
    tool_name: &str,
) -> anyhow::Result<bool> {
    let decision = policy
        .authorize(&AuthzRequest {
            principal: ctx.principal,
            verb: Verb::Invoke,
            resource: ResourceRef(format!("tool:{tool_name}")),
            channel: Some(ChannelInstanceId(ctx.channel_instance.clone())),
        })
        .await?;
    Ok(matches!(decision, Decision::Allow))
}

/// (name, image, description, args_json_schema::text, credentials, resources::text, timeout_seconds, needs_workspace)
type ToolManifestSqlRow = (
    String,
    String,
    String,
    String,
    Vec<String>,
    String,
    i32,
    bool,
);

/// JSONB columns are fetched cast to `::text` and parsed with `serde_json`
/// here, rather than via sqlx's `Json<T>` support, so this module needs no
/// extra sqlx cargo feature beyond what Tasks 1-4 already enabled.
async fn load_all_tool_manifests(pool: &sqlx::PgPool) -> anyhow::Result<Vec<ToolManifestRow>> {
    let rows: Vec<ToolManifestSqlRow> = sqlx::query_as(
        r#"SELECT name, image, description, args_json_schema::text, credentials,
                  resources::text, timeout_seconds, needs_workspace
           FROM tool_manifest"#,
    )
    .fetch_all(pool)
    .await?;

    rows.into_iter()
        .map(
            |(
                name,
                image,
                description,
                schema_text,
                credentials,
                resources_text,
                timeout_seconds,
                needs_workspace,
            )| {
                Ok(ToolManifestRow {
                    name,
                    image,
                    description,
                    args_json_schema: serde_json::from_str(&schema_text)?,
                    credentials,
                    resources: serde_json::from_str(&resources_text)?,
                    timeout_seconds,
                    needs_workspace,
                })
            },
        )
        .collect()
}

/// Architecture spec §7 step 6: `(registry ∪ coordinator built-ins) ∩
/// principal grants ∩ channel ceiling`. Unauthorized tools are simply
/// absent from the returned list -- invisible to the model, never
/// surfaced as a denial.
pub async fn visible_tool_list(
    pool: &sqlx::PgPool,
    policy: &dyn PolicyEngine,
    ctx: &TurnContext,
    builtins: &[Arc<dyn BuiltinTool>],
) -> anyhow::Result<Vec<VisibleTool>> {
    let mut visible = Vec::new();

    for row in load_all_tool_manifests(pool).await? {
        if authorize_tool(policy, ctx, &row.name).await? {
            visible.push(VisibleTool {
                name: row.name.clone(),
                description: row.description.clone(),
                input_schema: row.args_json_schema.clone(),
                source: ToolSource::Registry(row),
            });
        }
    }

    for b in builtins {
        if authorize_tool(policy, ctx, b.name()).await? {
            visible.push(VisibleTool {
                name: b.name().to_string(),
                description: b.description().to_string(),
                input_schema: b.input_schema(),
                source: ToolSource::Builtin(b.clone()),
            });
        }
    }

    Ok(visible)
}
