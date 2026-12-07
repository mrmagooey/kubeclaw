//! Env names, background Job constants and name helpers, and env resolution for tool Jobs.

use super::*;

/// Env names the scratch volume owns; a catalog entry with either name is dropped from the Job's env.
pub(super) const SCRATCH_ENVS: [&str; 2] = ["HOME", "TMPDIR"];

/// H13/H14/T11: the env the proxy injection owns; a same-named catalog `base_url_envs` entry is dropped from a Job
/// that gets the injection (and only from such a Job).
pub(crate) const PROXY_TOKEN_ENV: &str = "KUBECLAW_PROXY_TOKEN";
/// T11: the broker's `host:port`, for clients that cannot read `HTTPS_PROXY` (socat, ncat, ssh `ProxyCommand`).
/// Carries no secret.
pub(crate) const PROXY_HOSTPORT_ENV: &str = "KUBECLAW_PROXY_HOSTPORT";
pub(super) const PROXY_ENVS: [&str; 4] = [PROXY_TOKEN_ENV, "HTTPS_PROXY", "https_proxy", PROXY_HOSTPORT_ENV];

/// The log read cap (spec §11): 8 MiB deliberately stays under kubelet's default `containerLogMaxSize` (10 Mi).
pub(crate) const BACKGROUND_LOG_LIMIT_BYTES: usize = 8 * 1024 * 1024;
pub(crate) const BACKGROUND_JOB_TTL_SECONDS: i64 = 3600;
/// C1: a finished foreground Job (and, by ownerReference, its token Secret) is garbage-collected after this.
pub(crate) const FOREGROUND_JOB_TTL_SECONDS: i64 = 300;
/// Set (merge PATCH) on the Job once its invocation was written to stdin. "fed" is exactly the string `true`.
pub(crate) const FED_ANNOTATION: &str = "kubeclaw.io/fed";

pub(crate) fn bg_job_name(task: TaskId) -> String {
    format!("kubeclaw-bg-{}", task.0)
}

pub(crate) fn bg_secret_name(task: TaskId) -> String {
    format!("kubeclaw-bg-token-{}", task.0)
}

/// `deadline + 60 s`, NO clamp (D10): the pod's `activeDeadlineSeconds` is the kill switch if the coordinator is down.
pub(crate) fn background_token_ttl(deadline_seconds: u64) -> Duration {
    Duration::from_secs(deadline_seconds) + crate::config::BACKGROUND_TOKEN_SLACK
}

/// For each credential the tool declares, look up its catalog entry and
/// fold in that entry's `base_url_envs` — the env vars a tool's own SDK
/// reads to find the broker instead of the real upstream (architecture spec
/// §5.1, `crates/broker/src/catalog.rs`). A tool naming a credential with no
/// matching catalog entry is a registry/catalog mismatch — an operator
/// error, not something to silently drop and let the tool discover at
/// runtime via a missing env var it can't explain.
/// `resolve_base_url_envs` for a dispatch where `skip` names the manifest credentials that resolved to services: those have no
/// catalog entry by design and get their env from the `ServiceGrant` instead. Every other id is resolved (and a dangling one still
/// fails) exactly as before.
pub(super) fn resolve_base_url_envs_skipping(
    catalog: &Catalog,
    tool: &ToolManifestRow,
    skip: &[String],
) -> anyhow::Result<BTreeMap<String, String>> {
    let mut envs = BTreeMap::new();
    for credential in tool.credentials.iter().filter(|c| !skip.contains(c)) {
        let entry = catalog
            .entries
            .iter()
            .find(|e| &e.id == credential)
            .with_context(|| {
                format!(
                    "tool '{}' declares credential '{credential}', which has no catalog entry",
                    tool.name
                )
            })?;
        for (env_name, base_url) in &entry.base_url_envs {
            envs.insert(env_name.clone(), base_url.clone());
        }
    }
    Ok(envs)
}

/// The `pri` a tool token carries: the principal when descriptors are signed in (the broker derives per-user locators from it),
/// empty otherwise so a plain tool token is byte-identical to today's.
pub(super) fn token_pri(principal: &PrincipalId, services: &ServiceGrant) -> String {
    if services.descriptors.is_empty() {
        String::new()
    } else {
        principal.0.to_string()
    }
}

/// Spec §4.6: the `kubeclaw-gateway` entry's `base_url_envs` (e.g.
/// `ANTHROPIC_BASE_URL`), folded in for a tool that declares `uses.llm`.
pub(super) fn gateway_base_url_envs(catalog: &Catalog) -> anyhow::Result<BTreeMap<String, String>> {
    let entry = catalog
        .entries
        .iter()
        .find(|e| e.id == GATEWAY_CATALOG_ID)
        .context("tool declares uses.llm but the catalog has no 'kubeclaw-gateway' entry")?;
    Ok(entry.base_url_envs.clone())
}

/// Folds the gateway's env vars into `envs`. Registration checks for an
/// overlap against a startup catalog snapshot, but catalogs can change, so
/// a key set by BOTH a declared credential and the gateway is refused here
/// rather than silently resolved in favour of either.
fn fold_gateway_base_url_envs(
    catalog: &Catalog,
    envs: &mut BTreeMap<String, String>,
) -> anyhow::Result<()> {
    for (k, v) in gateway_base_url_envs(catalog)? {
        if envs.contains_key(&k) {
            anyhow::bail!(
                "env var '{k}' is set by both a declared credential and the 'kubeclaw-gateway' catalog entry"
            );
        }
        envs.insert(k, v);
    }
    Ok(())
}

pub(super) const LLM_DELEGATION_ENV: &str = "ANTHROPIC_API_KEY";
/// The ONE env entry that carries the delegation token for the OpenAI-shaped operations
/// (embeddings and chat); set once whenever either is declared.
pub(super) const OPERATION_DELEGATION_ENV: &str = "KUBECLAW_DELEGATION_TOKEN";
const EMBEDDINGS_BASE_URL_ENV: &str = "KUBECLAW_EMBEDDINGS_BASE_URL";
const CHAT_BASE_URL_ENV: &str = "KUBECLAW_CHAT_BASE_URL";
/// The gateway root for a tool that declares uses.attachments or background.reporting (GET /v1/attachments/:handle,
/// POST /v1/tasks/self/*).
const GATEWAY_URL_ENV: &str = "KUBECLAW_GATEWAY_URL";
/// The gateway entry's `base_url_envs` key whose value is the gateway base URL (spec R2).
const GATEWAY_BASE_URL_KEY: &str = "ANTHROPIC_BASE_URL";

/// The delegation token reaches the container by reference, never as a literal.
pub(super) fn delegation_env(name: &str, secret: &str) -> serde_json::Value {
    serde_json::json!({
        "name": name,
        "valueFrom": { "secretKeyRef": { "name": secret, "key": "delegation" } }
    })
}

/// The gateway base URL for a tool declaring `declared` (the full label: `uses.embeddings`, `background.reporting`, ...), WITHOUT
/// folding the entry's other env keys (an embeddings- or chat-only tool must not receive
/// `ANTHROPIC_BASE_URL`).
pub(super) fn gateway_operation_base_url(catalog: &Catalog, declared: &str) -> anyhow::Result<String> {
    catalog
        .entries
        .iter()
        .find(|e| e.id == GATEWAY_CATALOG_ID)
        .with_context(|| {
            format!("tool declares {declared} but the catalog has no 'kubeclaw-gateway' entry")
        })?
        .base_url_envs
        .get(GATEWAY_BASE_URL_KEY)
        .cloned()
        .with_context(|| {
            format!("the 'kubeclaw-gateway' catalog entry has no {GATEWAY_BASE_URL_KEY} base_url_envs key")
        })
}

/// V7: the name of the per-call Job a call with `job_id` (`ToolInvocation::job_id`) creates; what `volume_release_barrier` takes.
pub fn tool_job_name(tool_name: &str, turn_id: &str, job_id: uuid::Uuid) -> String {
    job_name(tool_name, turn_id, &job_id.to_string())
}

/// Sanitizes a tool name, a turn id fragment, and the per-attempt `job_id`
/// into a valid Kubernetes object name (`[a-z0-9-]`, max 63 chars, DNS-1123
/// label rules) — `tool.name` is already constrained to `^[a-z0-9_]+$` by
/// `manifest-tool.schema.json`, so the only translation needed there is
/// underscore-to-hyphen.
///
/// `job_id` must be folded in: opted-in (`parallel_safe`) calls of one
/// model reply run concurrently, so
/// two calls to the same tool within one turn are routine, not an edge
/// case. A name derived from `tool_name` + `turn_id` alone is identical for
/// both, and the second `jobs.create()` fails `AlreadyExists` — silently
/// breaking one of the two calls.
///
/// Uniqueness has to survive the 63-char truncation *by construction*, not
/// by luck of tool-name length. `manifest-tool.schema.json`'s pattern
/// (`^[a-z0-9_]+$`) sets no `maxLength`, so a long tool name is accepted by
/// the registry today. A naive "format the whole thing, then truncate the
/// tail" scheme cuts whatever's most recently appended first — here,
/// `job_part`, the one thing that actually distinguishes two parallel
/// calls to the same tool in the same turn — so a tool name of roughly
/// `63 - len("kubeclaw-tool-") = 49` characters or more silently drops
/// both `turn_part` and `job_part`, and the collision this function exists
/// to prevent comes right back. Reserving `turn_part` and `job_part`'s
/// budget first and truncating only `tool_part` to whatever's left makes
/// that impossible: the suffix that guarantees uniqueness is never the
/// part that gets cut.
pub(super) fn job_name(tool_name: &str, turn_id: &str, job_id: &str) -> String {
    const PREFIX: &str = "kubeclaw-tool-";
    const MAX_LEN: usize = 63;

    let turn_part: String = turn_id
        .chars()
        .filter(|c| c.is_alphanumeric())
        .take(8)
        .collect();
    let job_part: String = job_id
        .chars()
        .filter(|c| c.is_alphanumeric())
        .take(8)
        .collect();

    // Two literal '-' separators plus the two fixed-budget parts above are
    // reserved unconditionally; only `tool_part` gives up length.
    let reserved = PREFIX.len() + 1 + turn_part.len() + 1 + job_part.len();
    let tool_budget = MAX_LEN.saturating_sub(reserved);
    let tool_part: String = tool_name
        .replace('_', "-")
        .chars()
        .take(tool_budget)
        .collect();

    let name = format!("{PREFIX}{tool_part}-{turn_part}-{job_part}").to_lowercase();
    debug_assert!(
        name.len() <= MAX_LEN,
        "job name must fit the 63-char DNS-1123 limit by construction: {name:?} ({} chars)",
        name.len()
    );
    name
}

impl K8sJobRunner {
    /// The config-only half of starting a tool Job (catalog envs, gateway fold, reserved-env refusal, embeddings/chat
    /// URLs): every failure here is decided BEFORE anything is created. Shared by `attempt` and `start_bg`.
    pub(super) fn resolved_envs(
        &self,
        tool: &ToolManifestRow,
        services: &ServiceGrant,
    ) -> anyhow::Result<BTreeMap<String, String>> {
        let mut base_url_envs =
            resolve_base_url_envs_skipping(&self.catalog, tool, &services.service_ids)?;
        // Spec §4.6: a `uses.llm` tool also gets the gateway's base URL
        // env. A missing gateway entry or a key collision fails only this
        // call, like a dangling credential.
        if tool.uses.llm {
            fold_gateway_base_url_envs(&self.catalog, &mut base_url_envs)?;
        }
        // The delegation reaches the tool by secretKeyRef under its reserved names, and the
        // embeddings URL is computed below; a catalog `base_url_envs` entry naming ANY of them
        // would emit a duplicate, ambiguous env entry. Refused outright, before any Secret.
        if let Some(reserved) = crate::jobs::RESERVED_DELEGATION_ENVS
            .iter()
            .find(|n| base_url_envs.contains_key(**n))
        {
            anyhow::bail!(
                "env var '{reserved}' is reserved for the delegation token or the gateway URL but a catalog entry's base_url_envs sets it"
            );
        }
        // A `uses.embeddings` / `uses.chat` / `uses.attachments` tool, or one declaring `background.reporting`, gets the gateway
        // base URL (computed, not folded). The labels are the declaration as the author wrote it; the first missing-entry text
        // wins, so a tool declaring both attachments and reporting reads the `uses.attachments` text, and its single URL is
        // inserted once.
        for (declared, label, env_name) in [
            (tool.uses.embeddings, "uses.embeddings", EMBEDDINGS_BASE_URL_ENV),
            (tool.uses.chat, "uses.chat", CHAT_BASE_URL_ENV),
            (tool.uses.attachments, "uses.attachments", GATEWAY_URL_ENV),
            (tool.background_reporting, "background.reporting", GATEWAY_URL_ENV),
        ] {
            if declared {
                base_url_envs.insert(
                    env_name.to_string(),
                    gateway_operation_base_url(&self.catalog, label)?,
                );
            }
        }
        // Spec 5.1: where each resolved service lives. A name set by BOTH a catalog credential and a service, or one of the
        // coordinator's reserved names, is refused before anything is created.
        for (name, url) in &services.envs {
            if base_url_envs.contains_key(name) {
                anyhow::bail!(
                    "env var '{name}' is set by both a declared credential and a resolved service"
                );
            }
            if crate::jobs::RESERVED_DELEGATION_ENVS.contains(&name.as_str()) {
                anyhow::bail!("env var '{name}' is reserved and cannot name a service");
            }
            base_url_envs.insert(name.clone(), url.clone());
        }
        Ok(base_url_envs)
    }
}
