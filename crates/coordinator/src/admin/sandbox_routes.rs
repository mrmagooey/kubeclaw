//! `PUT|GET|DELETE /admin/sandboxes/:name` and `GET /admin/sandboxes` (docs/specs/2026-11-26-v2-sandbox-exec.md S1). Permission
//! `admin:sandboxes` (read for GET, admin for PUT/DELETE). Registration applies the defaults, so GET always returns explicit limits,
//! `network`, `approval` and `credentials`. A PUT answers with the stored sandbox plus `warnings` (always present, possibly empty).

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use kubeclaw_policy::Verb;
use kubeclaw_proto::{validate, SchemaKind};
use kubeclaw_store::sandbox::{self, SandboxManifest, SandboxPutOutcome};

use super::error::AdminError;
use super::pagination::{AdminQuery, Page, PageQuery};
use super::validation;
use super::{authenticated_principal, require_admin_grant, AdminState};
use super::AdminJson;

const RESOURCE: &str = "admin:sandboxes";

/// Shells and interpreters: an allowlist holding one is effectively arbitrary code (S5). Matched on the entry's basename.
pub const INTERPRETERS: &[&str] = &[
    "sh", "bash", "dash", "ash", "zsh", "busybox", "python", "python3", "pypy", "perl", "ruby",
    "node", "lua", "php", "env", "xargs",
];

/// True when the entry's basename, minus a trailing version suffix (`python3.11`, `node18`, `lua5.4`, `perl-5.36`), is a shell or interpreter.
pub fn is_interpreter(path: &str) -> bool {
    let base = basename(path);
    let stem = base.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.').trim_end_matches(['-', '_']);
    INTERPRETERS.contains(&base) || INTERPRETERS.contains(&stem)
}

/// The model is offered at most this many sandboxes per turn (S2); a bigger registry is warned about.
pub const OFFERED_PER_TURN: usize = 16;

pub const DEFAULT_TIMEOUT_SECONDS: u64 = 60;
pub const DEFAULT_CPU: &str = "1";
pub const DEFAULT_MEMORY: &str = "512Mi";
pub const DEFAULT_OUTPUT_MAX_BYTES: u64 = 262_144;
pub const DEFAULT_WORK_MIB: u64 = 256;

fn invalid(field: &str, message: impl Into<String>) -> AdminError {
    AdminError::bad_request("invalid_sandbox", message).with_field(field)
}

fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// A Kubernetes resource quantity: a positive decimal with an optional binary (`Ki`..`Ei`), decimal (`n u m k M G T P E`) suffix or
/// exponent. Syntax only; the API server has the last word.
pub fn is_quantity(s: &str) -> bool {
    let b = s.as_bytes();
    let mut i = 0;
    if b.first() == Some(&b'+') {
        i = 1;
    }
    let (mut int_digits, mut frac_digits, mut nonzero) = (0, 0, false);
    while i < b.len() && b[i].is_ascii_digit() {
        int_digits += 1;
        nonzero |= b[i] != b'0';
        i += 1;
    }
    if i < b.len() && b[i] == b'.' {
        i += 1;
        while i < b.len() && b[i].is_ascii_digit() {
            frac_digits += 1;
            nonzero |= b[i] != b'0';
            i += 1;
        }
    }
    if int_digits + frac_digits == 0 || !nonzero {
        return false;
    }
    let suffix = &s[i..];
    if matches!(suffix, "" | "n" | "u" | "m" | "k" | "M" | "G" | "T" | "P" | "E" | "Ki" | "Mi" | "Gi" | "Ti" | "Pi" | "Ei") {
        return true;
    }
    match suffix.strip_prefix(['e', 'E']) {
        Some(exp) => {
            let digits = exp.strip_prefix(['+', '-']).unwrap_or(exp);
            !digits.is_empty() && digits.bytes().all(|c| c.is_ascii_digit())
        }
        None => false,
    }
}

/// A DNS-1123 subdomain (a Kubernetes object name such as a RuntimeClass).
pub fn is_dns1123_subdomain(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 253
        && s.split('.').all(|label| {
            let b = label.as_bytes();
            !b.is_empty()
                && b.len() <= 63
                && b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
                && b[0] != b'-'
                && b[b.len() - 1] != b'-'
        })
}

fn limit_u64(limits: &serde_json::Map<String, serde_json::Value>, key: &str, default: u64) -> u64 {
    limits.get(key).and_then(|v| v.as_u64()).unwrap_or(default)
}

fn limit_quantity(
    limits: &serde_json::Map<String, serde_json::Value>,
    key: &str,
    default: &str,
) -> Result<String, AdminError> {
    match limits.get(key).and_then(|v| v.as_str()) {
        None => Ok(default.to_string()),
        Some(q) if is_quantity(q) => Ok(q.to_string()),
        Some(q) => Err(invalid(
            &format!("limits.{key}"),
            format!("limits.{key} {q:?} is not a valid Kubernetes quantity (for example \"500m\" or \"1Gi\")"),
        )),
    }
}

/// Everything registration checks, with the defaults applied. `Ok` carries the manifest as it will be stored.
pub fn validate_sandbox(
    body: &serde_json::Value,
    catalog: &kubeclaw_broker::Catalog,
    service_names: &std::collections::HashSet<String>,
) -> Result<SandboxManifest, AdminError> {
    if let Err(e) = validate(SchemaKind::ManifestSandbox, body) {
        let field = e.pointer.trim_start_matches('/').replace('/', ".");
        let msg = e.to_string();
        return Err(if field.is_empty() { AdminError::bad_request("invalid_sandbox", msg) } else { invalid(&field, msg) });
    }
    let obj = body.as_object().expect("the schema requires an object");
    let str_of = |k: &str| obj.get(k).and_then(|v| v.as_str()).map(str::to_string);

    let name = str_of("name").unwrap_or_default();
    let approval = str_of("approval").unwrap_or_else(|| "always".to_string());
    let network = str_of("network").unwrap_or_else(|| "none".to_string());
    let runtime_class = str_of("runtime_class");
    let credentials: Vec<String> = obj
        .get("credentials")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|c| c.as_str().map(str::to_string)).collect())
        .unwrap_or_default();

    // commands (S4, S5)
    let commands = obj.get("commands").cloned().unwrap_or_default();
    let mode = commands.get("mode").and_then(|m| m.as_str()).unwrap_or_default();
    if mode == "any" {
        if approval != "always" && runtime_class.is_none() {
            return Err(invalid(
                "commands",
                "commands.mode \"any\" lets the model run any program in the image; it requires approval \"always\" or a runtime_class",
            ));
        }
    } else {
        let allow: Vec<&str> = commands
            .get("allow")
            .and_then(|a| a.as_array())
            .map(|a| a.iter().filter_map(|p| p.as_str()).collect())
            .unwrap_or_default();
        let mut seen = std::collections::HashSet::new();
        for p in &allow {
            let bad = p.chars().any(|c| c.is_ascii_control() || c == ' ')
                || p.ends_with('/')
                || p.split('/').skip(1).any(|s| s.is_empty() || s == "." || s == "..");
            if bad {
                return Err(invalid(
                    "commands.allow",
                    format!("commands.allow entry {p:?} must be an absolute path to a program, without spaces, control characters, a trailing slash, or an empty, `.` or `..` segment"),
                ));
            }
            if !seen.insert(*p) {
                return Err(invalid("commands.allow", format!("commands.allow lists {p:?} twice")));
            }
        }
        if approval == "never" && runtime_class.is_none() {
            let risky: Vec<&str> = allow.iter().copied().filter(|p| is_interpreter(p)).collect();
            if !risky.is_empty() {
                return Err(invalid(
                    "commands.allow",
                    format!(
                        "commands.allow holds a shell or interpreter {risky:?}, which runs arbitrary code; it requires approval \"always\" or a runtime_class"
                    ),
                ));
            }
        }
    }

    // network and credentials (S5, S6)
    if !credentials.is_empty() {
        if network == "none" {
            return Err(invalid("credentials", "credentials need network \"broker\" or \"profile\"; a sandbox with network \"none\" holds none"));
        }
        if approval == "never" {
            return Err(invalid("credentials", "a sandbox with credentials requires approval \"always\""));
        }
        let unknown = validation::unknown_credential_ids_excluding_services(&credentials, catalog, service_names);
        if !unknown.is_empty() {
            return Err(invalid("credentials", format!("credentials not present in the broker catalog: {unknown:?}")));
        }
        let tunnel = validation::tunnel_or_verify_credential_ids(&credentials, catalog);
        if !tunnel.is_empty() {
            return Err(invalid(
                "credentials",
                format!("credentials naming a tunnel or verify-only catalog entry, which a sandbox may never hold: {tunnel:?}"),
            ));
        }
        let mut seen = std::collections::HashSet::new();
        if let Some(dup) = credentials.iter().find(|c| !seen.insert(c.as_str())) {
            return Err(invalid("credentials", format!("credentials lists {dup:?} twice")));
        }
    }
    if let Some(rc) = &runtime_class {
        if !is_dns1123_subdomain(rc) {
            return Err(invalid("runtime_class", format!("runtime_class {rc:?} is not a DNS-1123 subdomain")));
        }
    }

    // limits (S9)
    let empty = serde_json::Map::new();
    let given = obj.get("limits").and_then(|l| l.as_object()).unwrap_or(&empty);
    let limits = serde_json::json!({
        "timeout_seconds": limit_u64(given, "timeout_seconds", DEFAULT_TIMEOUT_SECONDS),
        "cpu": limit_quantity(given, "cpu", DEFAULT_CPU)?,
        "memory": limit_quantity(given, "memory", DEFAULT_MEMORY)?,
        "output_max_bytes": limit_u64(given, "output_max_bytes", DEFAULT_OUTPUT_MAX_BYTES),
        "work_mib": limit_u64(given, "work_mib", DEFAULT_WORK_MIB),
    });

    let run_as = match obj.get("run_as") {
        Some(r) => Some(serde_json::from_value(r.clone()).map_err(|e| invalid("run_as", format!("run_as: {e}")))?),
        None => None,
    };

    Ok(SandboxManifest {
        name,
        image: str_of("image").unwrap_or_default(),
        description: str_of("description").unwrap_or_default(),
        commands,
        network,
        credentials,
        runtime_class,
        limits,
        approval,
        run_as,
    })
}

/// Non-fatal findings of a registration (the PUT's `warnings`).
pub fn sandbox_warnings(
    m: &SandboxManifest,
    total_after_put: usize,
    scratch_ceiling: u32,
    profiles: &crate::egress::EgressProfiles,
) -> Vec<String> {
    let mut out = Vec::new();
    if m.approval == "always" {
        let risky: Vec<&str> = m
            .commands
            .get("allow")
            .and_then(|a| a.as_array())
            .map(|a| a.iter().filter_map(|p| p.as_str()).filter(|p| is_interpreter(p)).collect())
            .unwrap_or_default();
        if !risky.is_empty() {
            out.push(format!(
                "commands.allow holds a shell or interpreter {risky:?}: an allowlisted interpreter defeats the allowlist, so the approval prompt is the only control (find, awk, sed and git can also run other programs)"
            ));
        }
    }
    if total_after_put > OFFERED_PER_TURN {
        out.push(format!("only {OFFERED_PER_TURN} sandboxes are offered per turn; {total_after_put} are registered, so the rest (by name order) are never offered"));
    }
    let work = m.limits.get("work_mib").and_then(|v| v.as_u64()).unwrap_or(DEFAULT_WORK_MIB);
    if work > u64::from(scratch_ceiling) {
        out.push(format!("limits.work_mib {work} exceeds the operator ceiling {scratch_ceiling}; the sandbox will get {scratch_ceiling} MiB"));
    }
    // S18: the egress-profile binding of a sandbox is named `sandbox:<name>`.
    let binding = format!("sandbox:{}", m.name);
    if m.network == "profile" && profiles.binding_for(&binding).is_none() {
        out.push(format!("network is profile but no egress profile binds {binding}; calls will be refused until one does"));
    }
    if let (true, Some((p, b))) = (m.network == "profile", profiles.binding_for(&binding)) {
        if b.image != m.image {
            out.push(format!(
                "sandbox '{}' is bound to egress profile '{}' with image '{}'; this registration's image differs, so calls fail with an \
                 image-mismatch error until the registration matches the operator's binding (or the operator updates the profile and \
                 restarts the coordinator)",
                m.name, p.name, b.image
            ));
        }
    }
    out
}

pub async fn put_sandbox_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    Path(name): Path<String>,
    AdminJson(body): AdminJson<serde_json::Value>,
) -> Result<Response, AdminError> {
    let principal = authenticated_principal(&state, &headers).await?;
    require_admin_grant(state.policy.as_ref(), principal, RESOURCE, Verb::Admin).await?;

    let service_names: std::collections::HashSet<String> =
        sqlx::query_scalar("SELECT name FROM service WHERE owner_user_id IS NULL")
            .fetch_all(&state.pool)
            .await
            .map_err(|_| AdminError::internal())?
            .into_iter()
            .collect();
    let manifest = validate_sandbox(&body, &state.catalog, &service_names)?;
    if manifest.name != name {
        return Err(AdminError::bad_request(
            "invalid_sandbox",
            format!("URL name {name:?} does not match manifest name {:?}", manifest.name),
        )
        .with_field("name"));
    }

    let outcome = sandbox::put(&state.pool, &manifest).await.map_err(|e| {
        tracing::error!(error = %e, "sandbox put failed");
        AdminError::internal()
    })?;
    let status = match outcome {
        SandboxPutOutcome::Created => StatusCode::CREATED,
        SandboxPutOutcome::Updated => StatusCode::OK,
    };
    tracing::info!(
        admin = %principal.0, kind = "sandbox", name = %manifest.name, action = "put",
        outcome = if status == StatusCode::CREATED { "created" } else { "updated" },
        image = %manifest.image, network = %manifest.network, approval = %manifest.approval,
        credentials = ?manifest.credentials, runtime_class = ?manifest.runtime_class,
        "admin sandbox put"
    );
    let total = sandbox::list(&state.pool).await.map_err(|_| AdminError::internal())?.len();
    let warnings = sandbox_warnings(&manifest, total, state.tool_scratch_max_mib, &state.egress_profiles);
    let stored = sandbox::get(&state.pool, &manifest.name)
        .await
        .map_err(|_| AdminError::internal())?
        .ok_or_else(AdminError::internal)?;
    let mut out = serde_json::to_value(&stored).map_err(|_| AdminError::internal())?;
    out.as_object_mut().expect("a struct").insert("warnings".to_string(), serde_json::json!(warnings));
    Ok((status, Json(out)).into_response())
}

pub async fn get_sandbox_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Result<Json<SandboxManifest>, AdminError> {
    let principal = authenticated_principal(&state, &headers).await?;
    require_admin_grant(state.policy.as_ref(), principal, RESOURCE, Verb::Read).await?;
    sandbox::get(&state.pool, &name)
        .await
        .map_err(|_| AdminError::internal())?
        .map(Json)
        .ok_or_else(|| AdminError::not_found(format!("no sandbox named `{name}`")))
}

pub async fn list_sandboxes_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    AdminQuery(page): AdminQuery<PageQuery>,
) -> Result<Json<Page<SandboxManifest>>, AdminError> {
    let principal = authenticated_principal(&state, &headers).await?;
    require_admin_grant(state.policy.as_ref(), principal, RESOURCE, Verb::Read).await?;
    let page = page.resolve()?;
    let all = sandbox::list(&state.pool).await.map_err(|_| AdminError::internal())?;
    Ok(Json(Page::from_all(all, &page, |s| vec![s.name.clone()])))
}

pub async fn delete_sandbox_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Result<StatusCode, AdminError> {
    let principal = authenticated_principal(&state, &headers).await?;
    require_admin_grant(state.policy.as_ref(), principal, RESOURCE, Verb::Admin).await?;
    let deleted = sandbox::delete(&state.pool, &name).await.map_err(|_| AdminError::internal())?;
    if deleted {
        tracing::info!(admin = %principal.0, kind = "sandbox", name = %name, action = "delete", "admin sandbox delete");
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(AdminError::not_found(format!("no sandbox named `{name}`")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quantities() {
        for ok in ["1", "500m", "0.5", "1.5Gi", "512Mi", "2e3", "1E-3", "+1", "100M", ".5"] {
            assert!(is_quantity(ok), "{ok}");
        }
        for bad in ["", "0", "0m", "-1", "abc", "1Gb", "1 Gi", "Mi", "1e", "1.2.3", "1mi"] {
            assert!(!is_quantity(bad), "{bad}");
        }
    }

    #[test]
    fn dns_subdomains() {
        for ok in ["gvisor", "kata-qemu", "a.b.c", "x1"] {
            assert!(is_dns1123_subdomain(ok), "{ok}");
        }
        for bad in ["", "Gvisor", "-a", "a-", "a..b", "a_b", ".a", &"a".repeat(254)] {
            assert!(!is_dns1123_subdomain(bad), "{bad}");
        }
    }
}
