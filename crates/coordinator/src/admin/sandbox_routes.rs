//! `PUT|GET|DELETE /admin/sandboxes/:name` and `GET /admin/sandboxes` (docs/specs/2026-11-26-v2-sandbox-exec.md). Permission
//! `admin:sandboxes` (read for GET, admin for PUT/DELETE). Registration applies the defaults, so GET always returns explicit limits,
//! `network`, `approval` and `credentials`. A PUT answers with the stored sandbox plus `warnings` (always present, possibly empty).

use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use kubeclaw_proto::{validate, SchemaKind};
use kubeclaw_store::sandbox::{self, SandboxManifest, SandboxPutOutcome};

use super::error::AdminError;
use super::manifest_error::{name_mismatch, schema_error_as};
use super::strict::{echoable, AdminPath, NoParams, PageParams, StrictJson, StrictPage, StrictQuery};
use super::pagination::{Page};
use super::validation;
use super::access::Authed;
use super::{AdminState};


/// Shells, interpreters and program runners: an allowlist holding one is effectively arbitrary code. Matched on the entry's
/// basename. Best-effort only: any program in the image can run others (find, sed, git and so on), so this list narrows the obvious
/// cases and is not a boundary; the approval prompt and the runtime_class are the controls.
pub const INTERPRETERS: &[&str] = &[
    "sh", "bash", "dash", "ash", "zsh", "ksh", "mksh", "csh", "tcsh", "fish", "rbash", "busybox", "python", "python3", "pypy", "perl",
    "ruby", "node", "nodejs", "deno", "bun", "lua", "php", "tclsh", "pwsh", "awk", "gawk", "mawk", "env", "xargs", "nohup", "timeout",
    "nice", "sudo", "su", "chroot", "setsid", "stdbuf",
];

/// Upper bounds on the `cpu` and `memory` limits (cores, bytes).
pub const MAX_CPU_CORES: f64 = 64.0;
pub const MAX_MEMORY_BYTES: f64 = 256.0 * 1024.0 * 1024.0 * 1024.0;

/// The shape of one `commands.allow` entry: absolute, no whitespace, control or invisible formatting character, no trailing slash, no empty,
/// `.` or `..` segment. The admin route and the turn layer (which re-checks a stored row) share it.
pub fn is_command_path(p: &str) -> bool {
    p.starts_with('/')
        && !p.chars().any(|c| c.is_control() || c.is_whitespace() || crate::turn::rich::is_format_char(c))
        && !p.ends_with('/')
        && !p.split('/').skip(1).any(|s| s.is_empty() || s == "." || s == "..")
}

/// True when the entry's basename, minus a trailing version suffix (`python3.11`, `node18`, `lua5.4`, `perl-5.36`), is a shell or interpreter.
pub fn is_interpreter(path: &str) -> bool {
    let base = basename(path);
    let stem = base.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.').trim_end_matches(['-', '_']);
    INTERPRETERS.contains(&base) || INTERPRETERS.contains(&stem)
}

/// The model is offered at most this many sandboxes per turn; a bigger registry is warned about.
pub const OFFERED_PER_TURN: usize = 16;

pub const DEFAULT_TIMEOUT_SECONDS: u64 = 60;
pub const DEFAULT_CPU: &str = "1";
pub const DEFAULT_MEMORY: &str = "512Mi";
pub const DEFAULT_OUTPUT_MAX_BYTES: u64 = 262_144;
pub const DEFAULT_WORK_MIB: u64 = 256;
/// Defaults of a `warm` block (docs/specs/2026-11-26-v2-warm-sandboxes.md) and its lower bounds.
pub use kubeclaw_store::warm_sandbox::DEFAULT_IDLE_SECONDS as DEFAULT_WARM_IDLE_SECONDS;
pub const DEFAULT_WARM_MAX_SECONDS: u64 = 3600;
/// The `max_seconds` of a task-scoped warm block that sets none and of a hand-edited task row: the task ceiling's default.
pub const DEFAULT_WARM_TASK_MAX_SECONDS: u64 = 86_400;
pub const MIN_WARM_IDLE_SECONDS: u64 = 60;
pub const MIN_WARM_MAX_SECONDS: u64 = 300;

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

fn limit_u64(limits: &serde_json::Map<String, serde_json::Value>, key: &str, default: u64) -> Result<u64, AdminError> {
    match limits.get(key) {
        None => Ok(default),
        Some(v) => v.as_u64().ok_or_else(|| invalid(&format!("limits.{key}"), format!("limits.{key} must be an integer"))),
    }
}

/// The value of a syntactically valid quantity, in its base unit (cores or bytes).
fn quantity_value(s: &str) -> f64 {
    let end = s.find(|c: char| !(c.is_ascii_digit() || c == '.' || c == '+')).unwrap_or(s.len());
    let number: f64 = s[..end].parse().unwrap_or(f64::INFINITY);
    let suffix = &s[end..];
    let k = |n: i32| 1024f64.powi(n);
    let scale = match suffix {
        "" => 1.0,
        "n" => 1e-9,
        "u" => 1e-6,
        "m" => 1e-3,
        "k" => 1e3,
        "M" => 1e6,
        "G" => 1e9,
        "T" => 1e12,
        "P" => 1e15,
        "E" => 1e18,
        "Ki" => k(1),
        "Mi" => k(2),
        "Gi" => k(3),
        "Ti" => k(4),
        "Pi" => k(5),
        "Ei" => k(6),
        exp => match exp[1..].parse::<i32>() {
            Ok(e) => 10f64.powi(e),
            Err(_) => f64::INFINITY,
        },
    };
    number * scale
}

fn limit_quantity(
    limits: &serde_json::Map<String, serde_json::Value>,
    key: &str,
    default: &str,
    max: f64,
    max_text: &str,
) -> Result<String, AdminError> {
    match limits.get(key).and_then(|v| v.as_str()) {
        None => Ok(default.to_string()),
        Some(q) if !is_quantity(q) => Err(invalid(
            &format!("limits.{key}"),
            format!("limits.{key} is not a valid Kubernetes quantity (for example \"500m\" or \"1Gi\")"),
        )),
        Some(q) if quantity_value(q) > max => {
            Err(invalid(&format!("limits.{key}"), format!("limits.{key} exceeds the maximum of {max_text}")))
        }
        Some(q) => Ok(q.to_string()),
    }
}

/// The checks that need no database: integer limits (a float such as `300.0` or a string is refused, not defaulted), then the schema.
pub fn precheck_sandbox(body: &serde_json::Value) -> Result<(), AdminError> {
    if let Some(limits) = body.get("limits").and_then(|l| l.as_object()) {
        for key in ["timeout_seconds", "output_max_bytes", "work_mib"] {
            if let Some(v) = limits.get(key) {
                if v.as_u64().is_none() && !v.as_i64().is_some_and(|n| n < 0) {
                    return Err(invalid(&format!("limits.{key}"), format!("limits.{key} must be an integer")));
                }
            }
        }
    }
    validate(SchemaKind::ManifestSandbox, body).map_err(|e| schema_error_as("invalid_sandbox", &e))
}

/// Everything registration checks, with the defaults applied. `Ok` carries the manifest as it will be stored.
pub fn validate_sandbox(
    body: &serde_json::Value,
    catalog: &kubeclaw_broker::Catalog,
    service_names: &std::collections::HashSet<String>,
    warm_ceiling: u64,
    warm_task_ceiling: u64,
) -> Result<SandboxManifest, AdminError> {
    precheck_sandbox(body)?;
    let obj = body.as_object().expect("the schema requires an object");
    let str_of = |k: &str| obj.get(k).and_then(|v| v.as_str()).map(str::to_string);

    let internal = |what: &str| {
        tracing::error!(field = what, "sandbox manifest passed the schema without a required field");
        AdminError::internal()
    };
    let name = str_of("name").ok_or_else(|| internal("name"))?;
    let image = str_of("image").ok_or_else(|| internal("image"))?;
    let description = str_of("description").ok_or_else(|| internal("description"))?;
    if description.trim().is_empty() {
        return Err(invalid("description", "description must not be blank"));
    }
    let approval = str_of("approval").unwrap_or_else(|| "always".to_string());
    let network = str_of("network").unwrap_or_else(|| "none".to_string());
    let runtime_class = str_of("runtime_class");
    let credentials: Vec<String> = obj
        .get("credentials")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|c| c.as_str().map(str::to_string)).collect())
        .unwrap_or_default();

    // warm: ranges against the operator ceiling of its scope, defaults when the block is partial.
    let warm = match obj.get("warm") {
        None => None,
        Some(w) => Some(validate_warm(w, warm_ceiling, warm_task_ceiling)?),
    };
    if warm.is_some() && !credentials.is_empty() {
        return Err(invalid("warm", "a warm sandbox may not hold credentials (no long-lived tokens); remove warm or credentials"));
    }
    if approval == "first_use" {
        if warm.is_none() {
            return Err(invalid("approval", "approval \"first_use\" needs a warm block: it is once per command per warm sandbox"));
        }
        let allow: Vec<&str> = obj
            .get("commands")
            .and_then(|c| c.get("allow"))
            .and_then(|a| a.as_array())
            .map(|a| a.iter().filter_map(|p| p.as_str()).collect())
            .unwrap_or_default();
        if obj.get("commands").and_then(|c| c.get("mode")).and_then(|m| m.as_str()) != Some("allowlist") {
            return Err(invalid("approval", "approval \"first_use\" needs commands.mode \"allowlist\", not \"any\""));
        }
        let risky: Vec<&str> = allow.iter().copied().filter(|p| is_interpreter(p)).collect();
        if !risky.is_empty() {
            return Err(invalid(
                "commands.allow",
                "approval \"first_use\" is refused with a shell or interpreter in commands.allow: approving it once would approve any code",
            ));
        }
    }

    // commands. The schema only checks that it is an object; the diagnostics live here.
    let commands = obj.get("commands").cloned().ok_or_else(|| internal("commands"))?;
    let cobj = commands.as_object().ok_or_else(|| internal("commands"))?;
    if let Some(extra) = cobj.keys().find(|k| *k != "mode" && *k != "allow") {
        let field = format!("commands.{}", echoable(extra));
        return Err(AdminError::bad_request("unknown_field", "`commands` takes only `mode` and `allow`").with_field(field));
    }
    let mode = cobj.get("mode").and_then(|m| m.as_str()).unwrap_or_default();
    match mode {
        "any" => {
            if cobj.contains_key("allow") {
                return Err(invalid("commands.allow", "commands.mode \"any\" takes no allow list; use mode \"allowlist\" to list commands"));
            }
            if approval != "always" && runtime_class.is_none() {
                return Err(invalid(
                    "commands",
                    "commands.mode \"any\" lets the model run any program in the image; it requires approval \"always\" or a runtime_class",
                ));
            }
        }
        "allowlist" => {
            let list = cobj
                .get("allow")
                .and_then(|a| a.as_array())
                .ok_or_else(|| invalid("commands.allow", "commands.mode \"allowlist\" requires an allow array of absolute command paths"))?;
            if list.is_empty() {
                return Err(invalid("commands.allow", "commands.allow must list at least one command"));
            }
            if list.len() > 256 {
                return Err(invalid("commands.allow", format!("commands.allow lists {} commands; at most 256 are allowed", list.len())));
            }
            let mut allow: Vec<&str> = Vec::with_capacity(list.len());
            for item in list {
                allow.push(item.as_str().ok_or_else(|| invalid("commands.allow", "commands.allow entries must be strings"))?);
            }
            let mut seen = std::collections::HashSet::new();
            for p in &allow {
                if !p.starts_with('/') {
                    return Err(invalid("commands.allow", "commands.allow entries must be absolute paths (start with `/`)"));
                }
                if !is_command_path(p) {
                    return Err(invalid(
                        "commands.allow",
                        "commands.allow entries must be absolute paths to a program, without whitespace, control or invisible formatting characters, a trailing slash, or an empty, `.` or `..` segment",
                    ));
                }
                if !seen.insert(*p) {
                    return Err(invalid("commands.allow", "commands.allow lists a command twice"));
                }
            }
            if approval == "never" && runtime_class.is_none() {
                let risky: Vec<&str> = allow.iter().copied().filter(|p| is_interpreter(p)).collect();
                if !risky.is_empty() {
                    return Err(invalid(
                        "commands.allow",
                        "commands.allow holds a shell or interpreter, which runs arbitrary code; it requires approval \"always\" or a runtime_class",
                    ));
                }
            }
        }
        _ => return Err(invalid("commands.mode", "commands.mode must be \"allowlist\" or \"any\"")),
    }

    // network and credentials
    if !credentials.is_empty() {
        if network == "none" {
            return Err(invalid("credentials", "credentials need network \"broker\" or \"profile\"; a sandbox with network \"none\" holds none"));
        }
        if approval == "never" {
            return Err(invalid("credentials", "a sandbox with credentials requires approval \"always\""));
        }
        let unknown = validation::unknown_credential_ids_excluding_services(&credentials, catalog, service_names);
        if !unknown.is_empty() {
            return Err(invalid("credentials", "credentials names an entry that is not in the broker catalog"));
        }
        let tunnel = validation::tunnel_or_verify_credential_ids(&credentials, catalog);
        if !tunnel.is_empty() {
            return Err(invalid(
                "credentials",
                "credentials names a tunnel or verify-only catalog entry, which a sandbox may never hold",
            ));
        }
        let mut seen = std::collections::HashSet::new();
        if credentials.iter().any(|c| !seen.insert(c.as_str())) {
            return Err(invalid("credentials", "credentials lists an entry twice"));
        }
    }
    if let Some(rc) = &runtime_class {
        if !is_dns1123_subdomain(rc) {
            return Err(invalid("runtime_class", "runtime_class is not a DNS-1123 subdomain"));
        }
    }

    // limits
    let empty = serde_json::Map::new();
    let given = obj.get("limits").and_then(|l| l.as_object()).unwrap_or(&empty);
    let limits = serde_json::json!({
        "timeout_seconds": limit_u64(given, "timeout_seconds", DEFAULT_TIMEOUT_SECONDS)?,
        "cpu": limit_quantity(given, "cpu", DEFAULT_CPU, MAX_CPU_CORES, "64 cores")?,
        "memory": limit_quantity(given, "memory", DEFAULT_MEMORY, MAX_MEMORY_BYTES, "256Gi")?,
        "output_max_bytes": limit_u64(given, "output_max_bytes", DEFAULT_OUTPUT_MAX_BYTES)?,
        "work_mib": limit_u64(given, "work_mib", DEFAULT_WORK_MIB)?,
    });

    let run_as = match obj.get("run_as") {
        Some(r) => Some(serde_json::from_value(r.clone()).map_err(|_| invalid("run_as", "run_as does not match its expected shape"))?),
        None => None,
    };

    // volumes (V4): shape, `/work` allowed exactly, and with warm only for a task-scoped pod. Class existence, the read-only rule and the
    // classes a task pod may hold are checked with the classes loaded, in the route.
    let volumes: Vec<kubeclaw_store::volume::VolumeDecl> = match obj.get("volumes") {
        Some(v) => serde_json::from_value(v.clone()).map_err(|_| invalid("volumes", "volumes does not match its expected shape"))?,
        None => Vec::new(),
    };
    if !volumes.is_empty() {
        check_volumes_with_warm(warm.as_ref())?;
        super::volume_routes::check_decls(&volumes, true).map_err(|(field, msg)| invalid(&field, msg))?;
    }

    let export = export_flag(obj)?;
    Ok(SandboxManifest {
        name,
        image,
        description,
        commands,
        network,
        credentials,
        runtime_class,
        limits,
        approval,
        warm,
        run_as,
        volumes,
        export,
    })
}

/// `export` (docs/specs/2026-12-30-v2-run-file-export.md 9): an optional boolean, default true.
fn export_flag(obj: &serde_json::Map<String, serde_json::Value>) -> Result<bool, AdminError> {
    match obj.get("export") {
        None => Ok(true),
        Some(v) => v.as_bool().ok_or_else(|| invalid("export", "export is not a boolean")),
    }
}

/// Whether a validated `warm` block is task-scoped (`validate_warm` writes `scope` only for a task block).
fn is_task_warm(warm: Option<&serde_json::Value>) -> bool {
    warm.is_some_and(|w| w.get("scope").is_some())
}

/// `volumes` with `warm` is accepted only for a task-scoped pod: a conversation pod would hold the volume for the conversation's life.
fn check_volumes_with_warm(warm: Option<&serde_json::Value>) -> Result<(), AdminError> {
    if warm.is_some() && !is_task_warm(warm) {
        return Err(invalid("volumes", "volumes can be combined with warm only when warm.scope is task"));
    }
    Ok(())
}

/// A task-scoped warm pod holds its volumes for its life, so it may declare only `task` and `deployment` classes: a user-wide
/// (`principal`) or conversation-wide volume must not be held hostage by a pod. Other sandboxes are unrestricted.
pub fn check_warm_volume_classes(manifest: &SandboxManifest, classes: &[kubeclaw_store::volume::VolumeClass]) -> Result<(), AdminError> {
    if !is_task_warm(manifest.warm.as_ref()) {
        return Ok(());
    }
    for (i, d) in manifest.volumes.iter().enumerate() {
        match classes.iter().find(|c| c.name == d.class) {
            Some(c) if c.scope == "principal" || c.scope == "conversation" => {
                return Err(invalid(
                    &format!("volumes[{i}].class"),
                    "a task-scoped warm sandbox may mount only task and deployment volume classes",
                ))
            }
            _ => {}
        }
    }
    Ok(())
}

/// A `warm` block with its defaults applied. `scope` is `conversation` (default) or `task`; `max_seconds` is in `300..=ceiling` of the scope
/// (the conversation or the task ceiling) and `idle_seconds` in `60..=max_seconds`. An unset `max_seconds` defaults to 3600 capped at the
/// ceiling (the whole task ceiling for a task) and an unset `idle_seconds` to 900 capped at `max_seconds`, so a partial block is never
/// refused for a default. Only a task block stores its `scope`.
fn validate_warm(w: &serde_json::Value, conversation_ceiling: u64, task_ceiling: u64) -> Result<serde_json::Value, AdminError> {
    let obj = w.as_object().ok_or_else(|| invalid("warm", "warm must be an object"))?;
    let task = match obj.get("scope").map(|v| v.as_str()) {
        None | Some(Some("conversation")) => false,
        Some(Some("task")) => true,
        Some(_) => return Err(invalid("warm.scope", "warm.scope must be \"conversation\" or \"task\"")),
    };
    let ceiling = if task { task_ceiling } else { conversation_ceiling };
    let int = |key: &str| -> Result<Option<u64>, AdminError> {
        match obj.get(key) {
            None => Ok(None),
            Some(v) => v.as_u64().map(Some).ok_or_else(|| invalid(&format!("warm.{key}"), format!("warm.{key} must be an integer"))),
        }
    };
    let max = match int("max_seconds")? {
        Some(m) if !(MIN_WARM_MAX_SECONDS..=ceiling).contains(&m) => {
            return Err(invalid(
                "warm.max_seconds",
                format!("warm.max_seconds must be between {MIN_WARM_MAX_SECONDS} and the operator ceiling {ceiling}"),
            ))
        }
        Some(m) => m,
        None if task => ceiling,
        None => DEFAULT_WARM_MAX_SECONDS.min(ceiling),
    };
    let idle = match int("idle_seconds")? {
        Some(i) if !(MIN_WARM_IDLE_SECONDS..=max).contains(&i) => {
            return Err(invalid(
                "warm.idle_seconds",
                format!("warm.idle_seconds must be between {MIN_WARM_IDLE_SECONDS} and warm.max_seconds"),
            ))
        }
        Some(i) => i,
        None => DEFAULT_WARM_IDLE_SECONDS.min(max),
    };
    let mut out = serde_json::json!({ "idle_seconds": idle, "max_seconds": max });
    if task {
        out["scope"] = "task".into();
    }
    Ok(out)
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
                "commands.allow holds a shell or interpreter {risky:?}: an allowlisted interpreter defeats the allowlist, so the approval prompt is the only control (find, sed and git can also run other programs)"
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
    // The egress-profile binding of a sandbox is named `sandbox:<name>`.
    let binding = format!("sandbox:{}", m.name);
    if m.network == "profile" && profiles.binding_for(&binding).is_none() {
        out.push(format!("network is profile but no egress profile binds {binding}; calls will be refused until one does"));
    }
    if let (true, Some((p, b))) = (m.network == "profile", profiles.binding_for(&binding)) {
        if !b.binds(&m.image) {
            out.push(format!(
                "sandbox '{}' is bound to egress profile '{}' with {}; this registration's image differs, so calls fail with an \
                 image-mismatch error until the registration matches the operator's binding (or the operator updates the profiles \
                 file; a running coordinator picks it up within about a minute)",
                m.name,
                p.name,
                b.describe()
            ));
        }
    }
    out
}

pub async fn put_sandbox_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
    AdminPath(name): AdminPath<String>,
    StrictQuery(_): StrictQuery<NoParams>,
    StrictJson(body): StrictJson<serde_json::Value>,
) -> Result<Response, AdminError> {
    // Cheap body validation first; the services query is only needed to resolve credentials.
    precheck_sandbox(&body)?;
    let has_credentials = body.get("credentials").and_then(|c| c.as_array()).is_some_and(|c| !c.is_empty());
    let service_names: std::collections::HashSet<String> = if has_credentials {
        kubeclaw_store::service::operator_service_names(&state.pool)
            .await
            .map_err(|_| AdminError::internal())?
            .into_iter()
            .collect()
    } else {
        Default::default()
    };
    let mut manifest = validate_sandbox(
        &body,
        &state.catalog,
        &service_names,
        state.sandbox_warm_max_seconds,
        state.sandbox_warm_task_max_seconds,
    )?;
    let mut scopes = Vec::new();
    if !manifest.volumes.is_empty() {
        let classes = super::volume_routes::load_classes(&state.pool, &manifest.volumes).await?;
        manifest.volumes = super::volume_routes::resolve_decls(&manifest.volumes, &classes, false)
            .map_err(|(field, msg)| invalid(&field, msg))?;
        check_warm_volume_classes(&manifest, &classes)?;
        scopes = super::volume_routes::scopes_of(&classes);
    }
    if manifest.name != name {
        return Err(name_mismatch("name"));
    }

    // V4: naming a volume class the stored sandbox did not needs `admin:volumes` too; compared with the pre-image inside the store's
    // locked transaction (see `put_tool_route`).
    let may_add = manifest.volumes.is_empty() || super::volume_routes::may_add_classes(&state, principal).await?;
    let outcome = sandbox::put_guarded(&state.pool, &manifest, may_add, &scopes)
        .await
        .map_err(|e| super::volume_routes::put_error(e, "sandbox"))?;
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
    let total = sandbox::count(&state.pool).await.map_err(|_| AdminError::internal())?;
    let mut warnings = sandbox_warnings(&manifest, total, state.tool_scratch_max_mib, &state.egress_profiles.snapshot());
    // A sandbox's credentials reach the broker exactly like a tool's (`SandboxEntry::job_row`), so the model-credential warning applies.
    warnings.extend(validation::llm_credential_warnings("sandbox", &manifest.name, &manifest.credentials, &state.llm_credential_ids));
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
    _: Authed,
    AdminPath(name): AdminPath<String>,
    StrictQuery(_): StrictQuery<NoParams>,
) -> Result<Json<SandboxManifest>, AdminError> {
    sandbox::get(&state.pool, &name)
        .await
        .map_err(|_| AdminError::internal())?
        .map(Json)
        .ok_or_else(|| AdminError::not_found("no such sandbox"))
}

pub async fn list_sandboxes_route(
    State(state): State<Arc<AdminState>>,
    _: Authed,
    StrictQuery(q): StrictQuery<PageParams>,
) -> Result<Json<Page<SandboxManifest>>, AdminError> {
    let page = q.page().resolve()?;
    let all = sandbox::list(&state.pool).await.map_err(|_| AdminError::internal())?;
    Ok(Json(Page::from_all(all, &page, |s| vec![s.name.clone()])))
}

pub async fn delete_sandbox_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
    AdminPath(name): AdminPath<String>,
    StrictQuery(_): StrictQuery<NoParams>,
) -> Result<StatusCode, AdminError> {
    let deleted = sandbox::delete(&state.pool, &name).await.map_err(|_| AdminError::internal())?;
    if deleted {
        tracing::info!(admin = %principal.0, kind = "sandbox", name = %name, action = "delete", "admin sandbox delete");
    } else {
        super::strict::log_absent_delete("DELETE /admin/registry/sandboxes/:name", &name);
    }
    // Repeating a delete (or deleting a name that never existed: the two cannot be told apart) is `204` too.
    Ok(StatusCode::NO_CONTENT)
}

/// The declarations of these routes (the manifest is the published document of `crates/proto/schemas/manifest-sandbox.schema.json`).
pub(crate) fn api() -> Vec<super::openapi::RouteDoc> {
    use super::openapi::doc;
    use super::openapi::schema::*;
    vec![
        doc("GET", "/admin/sandboxes", "List sandboxes, ordered by name.", "sandboxes").paged().ok(200, page(r("Sandbox"))),
        doc("PUT", "/admin/sandboxes/:name", "Create or replace a sandbox (201 created, 200 replaced; `warnings` always present).", "sandboxes")
            .body(r("SandboxManifest"))
            .ok(201, r("SandboxPut"))
            .ok(200, r("SandboxPut"))
            .errors(&["invalid_sandbox", "name_mismatch", "invalid_volume", "escalation_refused"]),
        doc("GET", "/admin/sandboxes/:name", "One sandbox.", "sandboxes").ok(200, r("Sandbox")),
        doc("DELETE", "/admin/sandboxes/:name", "Delete a sandbox (repeatable).", "sandboxes").no_content(204),
    ]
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
